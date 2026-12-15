//! Protobuf conversion for the standalone typed-trace payload.
//!
//! This payload is intentionally not connected to `EventWrapper` or `EventArray` yet.

use std::{collections::BTreeMap, time::Duration};

use bytes::Bytes;
use chrono::{DateTime, TimeZone, Utc};
use vrl::value::KeyString;

use crate::event::{
    proto as wire,
    ser::DecodeError,
    typed_trace::{
        AttrMap, AttrValue, Attributes, DatadogAgentEnvelope, DatadogChunkContext,
        DatadogSpanContext, DroppedCount, IdField, OtlpSpanFlags, SamplingPriority, Scope, Span,
        SpanEvent, SpanId, SpanKind, SpanLink, SpanStatus, TraceConversionIssue,
        TraceConversionReporter, TraceEvent, TraceId, TraceState,
    },
};

const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// Encodes a typed trace into its standalone protobuf payload.
///
/// Numeric values outside the unsigned nanosecond wire domain are clamped and reported.
pub fn encode(event: &TraceEvent, reporter: &mut impl TraceConversionReporter) -> wire::TypedTrace {
    wire::TypedTrace {
        trace_id: event.trace_id().to_bytes().to_vec(),
        resource: Some(encode_resource(event.resource())),
        scope: Some(encode_scope(event.scope())),
        datadog: Some(encode_datadog_context(event)),
        spans: event
            .spans()
            .iter()
            .map(|span| encode_span(span, reporter))
            .collect(),
        metadata_full: Some(event.metadata().clone().into()),
    }
}

/// Decodes a standalone typed-trace protobuf payload.
///
/// A malformed top-level trace ID rejects the event. Invalid span and link identifiers drop
/// only their containing item, report the issue, and allow sibling items to continue.
///
/// # Errors
///
/// Returns [`DecodeError::InvalidTraceId`] for a zero or malformed top-level ID, or the existing
/// metadata decode error when embedded metadata values are invalid.
pub fn decode(
    proto: wire::TypedTrace,
    reporter: &mut impl TraceConversionReporter,
) -> Result<TraceEvent, DecodeError> {
    let trace_id = TraceId::from_slice(&proto.trace_id).map_err(|_| DecodeError::InvalidTraceId)?;
    let metadata = proto
        .metadata_full
        .map(TryInto::try_into)
        .transpose()?
        .unwrap_or_default();
    let resource = decode_resource(proto.resource.unwrap_or_default());
    let scope = decode_scope(proto.scope.unwrap_or_default());

    let mut event = TraceEvent::new_with_metadata(trace_id, metadata);
    *event.resource_mut() = resource;
    *event.scope_mut() = scope;
    decode_datadog_context(proto.datadog.unwrap_or_default(), &mut event);

    for span_proto in proto.spans {
        if let Some(span) = decode_span(span_proto, reporter) {
            event.spans_mut().push(span);
        }
    }

    Ok(event)
}

fn encode_resource(resource: &crate::event::typed_trace::Resource) -> wire::TypedTraceResource {
    wire::TypedTraceResource {
        service: resource.service.clone(),
        environment: resource.environment.clone(),
        host: resource.host.clone(),
        attributes: encode_attributes(&resource.attributes),
        schema_url: resource.schema_url.clone(),
        dropped_attributes_count: resource.dropped_attributes_count.get(),
    }
}

fn decode_resource(resource: wire::TypedTraceResource) -> crate::event::typed_trace::Resource {
    crate::event::typed_trace::Resource {
        service: resource.service,
        environment: resource.environment,
        host: resource.host,
        attributes: decode_attributes(resource.attributes),
        schema_url: resource.schema_url,
        dropped_attributes_count: DroppedCount::new(resource.dropped_attributes_count),
    }
}

fn encode_scope(scope: &Scope) -> wire::TypedTraceScope {
    wire::TypedTraceScope {
        name: scope.name.clone(),
        version: scope.version.clone(),
        attributes: encode_attributes(&scope.attributes),
        schema_url: scope.schema_url.clone(),
        dropped_attributes_count: scope.dropped_attributes_count.get(),
    }
}

fn decode_scope(scope: wire::TypedTraceScope) -> Scope {
    Scope {
        name: scope.name,
        version: scope.version,
        attributes: decode_attributes(scope.attributes),
        schema_url: scope.schema_url,
        dropped_attributes_count: DroppedCount::new(scope.dropped_attributes_count),
    }
}

fn encode_datadog_context(event: &TraceEvent) -> wire::TypedTraceDatadogContext {
    let context = event.datadog();
    wire::TypedTraceDatadogContext {
        agent: context.agent().map(|agent| wire::TypedTraceDatadogAgent {
            host_name: agent.host_name.clone(),
            env: agent.env.clone(),
            agent_version: agent.agent_version.clone(),
            target_tps: encode_f64(agent.target_tps),
            error_tps: encode_f64(agent.error_tps),
            rare_sampler_enabled: agent.rare_sampler_enabled,
            tags: encode_attributes(&agent.tags),
        }),
        tracer: Some(wire::TypedTraceDatadogTracer {
            tags: encode_attributes(&context.tracer().tags),
        }),
        chunk: context.chunk().map(|chunk| wire::TypedTraceDatadogChunk {
            sampling_priority: chunk.priority.map(SamplingPriority::to_i32),
            origin: chunk.origin.clone(),
            dropped: chunk.dropped,
            tags: encode_attributes(&chunk.tags),
            sampling_mechanism: chunk.sampling_mechanism,
        }),
    }
}

fn decode_datadog_context(context: wire::TypedTraceDatadogContext, event: &mut TraceEvent) {
    let datadog = event.datadog_mut();
    datadog.set_agent(context.agent.map(|agent| DatadogAgentEnvelope {
        host_name: agent.host_name,
        env: agent.env,
        agent_version: agent.agent_version,
        target_tps: agent.target_tps.unwrap_or(0.0),
        error_tps: agent.error_tps.unwrap_or(0.0),
        rare_sampler_enabled: agent.rare_sampler_enabled,
        tags: decode_attributes(agent.tags),
    }));
    datadog.tracer_mut().tags = context
        .tracer
        .map_or_default(|tracer| decode_attributes(tracer.tags));
    datadog.set_chunk(context.chunk.map(|chunk| DatadogChunkContext {
        priority: chunk.sampling_priority.map(SamplingPriority::from_i32),
        origin: chunk.origin,
        dropped: chunk.dropped,
        sampling_mechanism: chunk.sampling_mechanism,
        tags: decode_attributes(chunk.tags),
    }));
}

fn encode_span(span: &Span, reporter: &mut impl TraceConversionReporter) -> wire::TypedTraceSpan {
    wire::TypedTraceSpan {
        span_id: span.span_id.to_bytes().to_vec(),
        parent_span_id: span.parent_span_id.map(|id| id.to_bytes().to_vec()),
        trace_state: span.trace_state.as_str().to_owned(),
        flags: span.flags.bits(),
        name: span.name.clone(),
        kind: span.kind.to_i32(),
        start_time_unix_nano: encode_timestamp(span.start_time, reporter),
        duration_nanos: encode_duration(span.duration, reporter),
        status_code: span.status.to_i32(),
        status_message: span.status.message().to_owned(),
        datadog: Some(encode_datadog_span(&span.datadog)),
        attributes: encode_attributes(&span.attributes),
        events: span
            .events
            .iter()
            .map(|event| encode_span_event(event, reporter))
            .collect(),
        links: span.links.iter().map(encode_span_link).collect(),
        dropped_attributes_count: span.dropped_attributes_count.get(),
        dropped_events_count: span.dropped_events_count.get(),
        dropped_links_count: span.dropped_links_count.get(),
    }
}

fn decode_span(
    proto: wire::TypedTraceSpan,
    reporter: &mut impl TraceConversionReporter,
) -> Option<Span> {
    let span_id = match SpanId::from_slice(&proto.span_id) {
        Ok(id) => id,
        Err(error) => {
            reporter.report(TraceConversionIssue::RejectedSpan {
                field: IdField::SpanId,
                error,
            });
            return None;
        }
    };
    let parent_span_id = match proto.parent_span_id {
        Some(bytes) => match SpanId::from_slice(&bytes) {
            Ok(id) => Some(id),
            Err(error) => {
                reporter.report(TraceConversionIssue::RejectedSpan {
                    field: IdField::ParentSpanId,
                    error,
                });
                return None;
            }
        },
        None => None,
    };

    if matches!(proto.status_code, SpanStatus::UNSET | SpanStatus::OK)
        && !proto.status_message.is_empty()
    {
        reporter.report(TraceConversionIssue::NonconformingStatus);
    }

    let mut span = Span::new(span_id, proto.name);
    span.parent_span_id = parent_span_id;
    span.trace_state = TraceState::from_raw(proto.trace_state);
    span.flags = OtlpSpanFlags::from(proto.flags);
    span.kind = SpanKind::from_i32(proto.kind);
    span.start_time = decode_timestamp(proto.start_time_unix_nano);
    span.duration = Duration::from_nanos(proto.duration_nanos);
    span.status = SpanStatus::from_i32(proto.status_code, proto.status_message);
    span.datadog = decode_datadog_span(proto.datadog.unwrap_or_default());
    span.attributes = decode_attributes(proto.attributes);
    span.events = proto.events.into_iter().map(decode_span_event).collect();
    span.links = Vec::with_capacity(proto.links.len());
    span.dropped_attributes_count = DroppedCount::new(proto.dropped_attributes_count);
    span.dropped_events_count = DroppedCount::new(proto.dropped_events_count);
    span.dropped_links_count = DroppedCount::new(proto.dropped_links_count);

    for link_proto in proto.links {
        if let Some(link) = decode_span_link(link_proto, reporter) {
            span.links.push(link);
        } else {
            span.dropped_links_count.increment(1);
        }
    }
    Some(span)
}

fn encode_datadog_span(context: &DatadogSpanContext) -> wire::TypedTraceDatadogSpan {
    wire::TypedTraceDatadogSpan {
        resource_name: context.resource_name.clone(),
        span_type: context.span_type.clone(),
        meta_struct: context
            .meta_struct
            .iter()
            .map(|(key, value)| (key.as_ref().to_owned(), value.to_vec()))
            .collect(),
    }
}

fn decode_datadog_span(context: wire::TypedTraceDatadogSpan) -> DatadogSpanContext {
    DatadogSpanContext {
        resource_name: context.resource_name,
        span_type: context.span_type,
        meta_struct: context
            .meta_struct
            .into_iter()
            .map(|(key, value)| (KeyString::from(key), Bytes::from(value)))
            .collect(),
    }
}

fn encode_span_event(
    event: &SpanEvent,
    reporter: &mut impl TraceConversionReporter,
) -> wire::TypedTraceSpanEvent {
    wire::TypedTraceSpanEvent {
        name: event.name.clone(),
        time_unix_nano: encode_timestamp(event.time, reporter),
        attributes: encode_attributes(&event.attributes),
        dropped_attributes_count: event.dropped_attributes_count.get(),
    }
}

fn decode_span_event(event: wire::TypedTraceSpanEvent) -> SpanEvent {
    SpanEvent {
        name: event.name,
        time: decode_timestamp(event.time_unix_nano),
        attributes: decode_attributes(event.attributes),
        dropped_attributes_count: DroppedCount::new(event.dropped_attributes_count),
    }
}

fn encode_span_link(link: &SpanLink) -> wire::TypedTraceSpanLink {
    wire::TypedTraceSpanLink {
        trace_id: link.trace_id.to_bytes().to_vec(),
        span_id: link.span_id.to_bytes().to_vec(),
        trace_state: link.trace_state.as_str().to_owned(),
        flags: link.flags.bits(),
        attributes: encode_attributes(&link.attributes),
        dropped_attributes_count: link.dropped_attributes_count.get(),
    }
}

fn decode_span_link(
    link: wire::TypedTraceSpanLink,
    reporter: &mut impl TraceConversionReporter,
) -> Option<SpanLink> {
    let trace_id = match TraceId::from_slice(&link.trace_id) {
        Ok(id) => id,
        Err(error) => {
            reporter.report(TraceConversionIssue::DroppedLink {
                field: IdField::TraceId,
                error,
            });
            return None;
        }
    };
    let span_id = match SpanId::from_slice(&link.span_id) {
        Ok(id) => id,
        Err(error) => {
            reporter.report(TraceConversionIssue::DroppedLink {
                field: IdField::SpanId,
                error,
            });
            return None;
        }
    };

    Some(SpanLink {
        trace_id,
        span_id,
        trace_state: TraceState::from_raw(link.trace_state),
        flags: OtlpSpanFlags::from(link.flags),
        attributes: decode_attributes(link.attributes),
        dropped_attributes_count: DroppedCount::new(link.dropped_attributes_count),
    })
}

fn encode_attributes(attributes: &Attributes) -> BTreeMap<String, wire::TypedTraceAttributeValue> {
    attributes
        .iter()
        .map(|(key, value)| (key.as_ref().to_owned(), encode_attr_value(value)))
        .collect()
}

fn decode_attributes(attributes: BTreeMap<String, wire::TypedTraceAttributeValue>) -> Attributes {
    attributes
        .into_iter()
        .map(|(key, value)| (KeyString::from(key), decode_attr_value(value)))
        .collect()
}

fn encode_attr_value(value: &AttrValue) -> wire::TypedTraceAttributeValue {
    use wire::typed_trace_attribute_value::Kind;

    let kind = match value {
        AttrValue::String(value) => Kind::String(value.clone()),
        AttrValue::Bytes(value) => Kind::Bytes(value.to_vec()),
        AttrValue::Bool(value) => Kind::Boolean(*value),
        AttrValue::Integer(value) => Kind::Integer(*value),
        AttrValue::Float(value) => Kind::Double(*value),
        AttrValue::Array(values) => Kind::Array(wire::TypedTraceAttributeArray {
            values: values.iter().map(encode_attr_value).collect(),
        }),
        AttrValue::Map(values) => Kind::Object(wire::TypedTraceAttributeMap {
            fields: encode_attr_map(values),
        }),
        AttrValue::Null => return wire::TypedTraceAttributeValue { kind: None },
    };
    wire::TypedTraceAttributeValue { kind: Some(kind) }
}

fn encode_attr_map(values: &AttrMap) -> BTreeMap<String, wire::TypedTraceAttributeValue> {
    values
        .iter()
        .map(|(key, value)| (key.as_ref().to_owned(), encode_attr_value(value)))
        .collect()
}

fn decode_attr_value(value: wire::TypedTraceAttributeValue) -> AttrValue {
    use wire::typed_trace_attribute_value::Kind;

    match value.kind {
        Some(Kind::String(value)) => AttrValue::String(value),
        Some(Kind::Bytes(value)) => AttrValue::Bytes(Bytes::from(value)),
        Some(Kind::Boolean(value)) => AttrValue::Bool(value),
        Some(Kind::Integer(value)) => AttrValue::Integer(value),
        Some(Kind::Double(value)) => AttrValue::Float(value),
        Some(Kind::Array(values)) => {
            AttrValue::Array(values.values.into_iter().map(decode_attr_value).collect())
        }
        Some(Kind::Object(values)) => AttrValue::Map(decode_attr_map(values.fields)),
        None => AttrValue::Null,
    }
}

fn decode_attr_map(values: BTreeMap<String, wire::TypedTraceAttributeValue>) -> AttrMap {
    values
        .into_iter()
        .map(|(key, value)| (KeyString::from(key), decode_attr_value(value)))
        .collect()
}

fn encode_timestamp(timestamp: DateTime<Utc>, reporter: &mut impl TraceConversionReporter) -> u64 {
    let nanos = i128::from(timestamp.timestamp()) * i128::from(NANOS_PER_SECOND)
        + i128::from(timestamp.timestamp_subsec_nanos());
    if nanos < 0 {
        reporter.report(TraceConversionIssue::ClampedTimestamp);
        0
    } else if let Ok(nanos) = u64::try_from(nanos) {
        nanos
    } else {
        reporter.report(TraceConversionIssue::ClampedTimestamp);
        u64::MAX
    }
}

fn decode_timestamp(nanos: u64) -> DateTime<Utc> {
    // `u64::MAX` nanoseconds falls in year 2554, well inside chrono's range.
    let seconds = i64::try_from(nanos / NANOS_PER_SECOND).unwrap_or(i64::MAX);
    let subsec_nanos = u32::try_from(nanos % NANOS_PER_SECOND).unwrap_or_default();
    Utc.timestamp_opt(seconds, subsec_nanos)
        .single()
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

fn encode_f64(value: f64) -> Option<f64> {
    (value.to_bits() != 0).then_some(value)
}

fn encode_duration(duration: Duration, reporter: &mut impl TraceConversionReporter) -> u64 {
    if let Ok(nanos) = u64::try_from(duration.as_nanos()) {
        nanos
    } else {
        reporter.report(TraceConversionIssue::ClampedDuration);
        u64::MAX
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc, time::Duration};

    use bytes::Bytes;
    use chrono::{DateTime, TimeZone, Utc};
    use proptest::prelude::*;
    use prost::Message;
    use vector_common::config::ComponentKey;
    use vrl::value::KeyString;

    use super::{decode, encode};
    use crate::{
        config::OutputId,
        event::{
            TraceLayout, proto as wire,
            typed_trace::{
                AttrMap, AttrValue, Attributes, DatadogAgentEnvelope, DatadogChunkContext,
                DatadogSpanContext, DroppedCount, OtlpSpanFlags, SamplingPriority, Span, SpanEvent,
                SpanId, SpanKind, SpanLink, SpanStatus, TraceEvent, TraceId, TraceState,
                conversion::TraceConversionCounts,
            },
        },
    };

    fn trace_id(value: u128) -> TraceId {
        TraceId::new(value).expect("non-zero test trace ID")
    }

    fn span_id(value: u64) -> SpanId {
        SpanId::new(value).expect("non-zero test span ID")
    }

    fn at_nanos(nanos: u64) -> DateTime<Utc> {
        let seconds = i64::try_from(nanos / 1_000_000_000).expect("test timestamp fits i64");
        let subsec = u32::try_from(nanos % 1_000_000_000).expect("subsecond fits u32");
        Utc.timestamp_opt(seconds, subsec)
            .single()
            .expect("valid timestamp")
    }

    fn round_trip(event: &TraceEvent) -> (TraceEvent, TraceConversionCounts) {
        let mut encode_issues = TraceConversionCounts::default();
        let proto = encode(event, &mut encode_issues);
        let bytes = proto.encode_to_vec();
        let proto = wire::TypedTrace::decode(bytes.as_slice()).expect("valid typed-trace proto");
        let mut decode_issues = TraceConversionCounts::default();
        let decoded = decode(proto, &mut decode_issues).expect("valid typed-trace event");
        assert_eq!(encode_issues, TraceConversionCounts::default());
        (decoded, decode_issues)
    }

    fn attr_value_strategy() -> BoxedStrategy<AttrValue> {
        let leaf = prop_oneof![
            any::<String>().prop_map(AttrValue::String),
            proptest::collection::vec(any::<u8>(), 0..8)
                .prop_map(|bytes| AttrValue::Bytes(Bytes::from(bytes))),
            any::<bool>().prop_map(AttrValue::Bool),
            any::<i64>().prop_map(AttrValue::Integer),
            any::<u64>().prop_map(|bits| AttrValue::Float(f64::from_bits(bits))),
            Just(AttrValue::Null),
        ]
        .boxed();

        leaf.prop_recursive(3, 24, 4, |inner| {
            prop_oneof![
                proptest::collection::vec(inner.clone(), 0..4).prop_map(AttrValue::Array),
                proptest::collection::vec(("[a-z]{1,5}", inner), 0..4).prop_map(|entries| {
                    AttrValue::Map(
                        entries
                            .into_iter()
                            .map(|(key, value)| (KeyString::from(key), value))
                            .collect(),
                    )
                }),
            ]
        })
        .boxed()
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn typed_trace_proto_round_trips(
            trace in 1_u128..=u128::MAX,
            span_id_value in 1_u64..=u64::MAX,
            parent_id in prop::option::of(1_u64..=u64::MAX),
            link_trace in 1_u128..=u128::MAX,
            link_span in 1_u64..=u64::MAX,
            start_nanos in 0_u64..=u64::MAX,
            duration_nanos in any::<u64>(),
            flags in any::<u32>(),
            kind in any::<i32>(),
            status_code in any::<i32>(),
            status_message in any::<String>(),
            sampling_priority in any::<i32>(),
            sampling_mechanism in any::<u32>(),
            agent_tps_bits in any::<u64>(),
            optional_string in prop::option::of(any::<String>()),
            agent_present in any::<bool>(),
            chunk_present in any::<bool>(),
            attr in attr_value_strategy(),
        ) {
            let mut event = TraceEvent::new(trace_id(trace));
            event.resource_mut().service = optional_string.clone();
            event.resource_mut().environment = Some(String::new());
            event.resource_mut().attributes.insert("resource", attr.clone());
            event.scope_mut().name = optional_string.clone();
            event.scope_mut().schema_url = Some(String::new());
            event.scope_mut().attributes.insert("scope", attr.clone());

            if agent_present {
                event.datadog_mut().set_agent(Some(DatadogAgentEnvelope {
                    host_name: optional_string.clone().unwrap_or_default(),
                    target_tps: f64::from_bits(agent_tps_bits),
                    tags: Attributes::new(),
                    ..DatadogAgentEnvelope::default()
                }));
            }
            if chunk_present {
                event.datadog_mut().set_chunk(Some(DatadogChunkContext {
                    priority: Some(SamplingPriority::from_i32(sampling_priority)),
                    origin: optional_string.clone(),
                    sampling_mechanism: Some(sampling_mechanism),
                    tags: Attributes::new(),
                    ..DatadogChunkContext::default()
                }));
            }
            event.datadog_mut().tracer_mut().tags.insert("tracer", attr.clone());

            let mut span = Span::new(span_id(span_id_value), "generated span");
            span.parent_span_id = parent_id.map(span_id);
            span.trace_state = TraceState::from_raw(optional_string.clone().unwrap_or_default());
            span.flags = OtlpSpanFlags::from(flags);
            span.kind = SpanKind::from_i32(kind);
            span.start_time = at_nanos(start_nanos);
            span.duration = Duration::from_nanos(duration_nanos);
            span.status = SpanStatus::from_i32(status_code, status_message);
            span.datadog = DatadogSpanContext {
                resource_name: optional_string,
                span_type: Some(String::new()),
                meta_struct: BTreeMap::from([(
                    KeyString::from("trace-meta"),
                    Bytes::from_static(b"\x00\xff"),
                )]),
            };
            span.attributes.insert("span", attr.clone());
            span.events.push(SpanEvent {
                name: "event".into(),
                time: at_nanos(start_nanos),
                attributes: Attributes::from_iter([("event".into(), attr.clone())]),
                dropped_attributes_count: DroppedCount::new(3),
            });
            span.links.push(SpanLink {
                trace_id: trace_id(link_trace),
                span_id: span_id(link_span),
                trace_state: TraceState::from_raw("vendor=value"),
                flags: OtlpSpanFlags::from(flags.rotate_left(7)),
                attributes: Attributes::from_iter([("link".into(), attr)]),
                dropped_attributes_count: DroppedCount::new(4),
            });
            event.spans_mut().push(span);

            let (decoded, issues) = round_trip(&event);
            prop_assert_eq!(decoded, event);
            prop_assert_eq!(issues, TraceConversionCounts::default());
        }
    }

    #[test]
    fn identifiers_encode_as_fixed_width_big_endian_bytes() {
        let mut event = TraceEvent::new(trace_id(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210));
        let mut span = Span::new(span_id(0x0123_4567_89ab_cdef), "id bytes");
        span.parent_span_id = Some(span_id(0x8877_6655_4433_2211));
        span.links.push(SpanLink {
            trace_id: trace_id(0xffee_ddcc_bbaa_9988_7766_5544_3322_1100),
            span_id: span_id(0xfedc_ba98_7654_3210),
            trace_state: TraceState::default(),
            flags: OtlpSpanFlags::none(),
            attributes: Attributes::new(),
            dropped_attributes_count: DroppedCount::ZERO,
        });
        event.spans_mut().push(span);

        let proto = encode(&event, &mut TraceConversionCounts::default());
        assert_eq!(
            proto.trace_id,
            vec![
                0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54,
                0x32, 0x10,
            ]
        );
        assert_eq!(
            proto.spans[0].span_id,
            vec![0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef]
        );
        assert_eq!(
            proto.spans[0].parent_span_id,
            Some(vec![0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11])
        );
        assert_eq!(
            proto.spans[0].links[0].trace_id,
            vec![
                0xff, 0xee, 0xdd, 0xcc, 0xbb, 0xaa, 0x99, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22,
                0x11, 0x00,
            ]
        );
        assert_eq!(
            proto.spans[0].links[0].span_id,
            vec![0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32, 0x10]
        );
    }

    #[test]
    fn optional_presence_and_empty_strings_survive() {
        let mut event = TraceEvent::new(trace_id(1));
        event.resource_mut().service = Some(String::new());
        event.resource_mut().schema_url = Some(String::new());
        event.scope_mut().name = Some(String::new());
        event.scope_mut().version = Some(String::new());
        let mut span = Span::new(span_id(1), "s");
        span.parent_span_id = Some(span_id(2));
        span.datadog.resource_name = Some(String::new());
        span.datadog.span_type = Some(String::new());
        event.spans_mut().push(span);
        event
            .datadog_mut()
            .set_agent(Some(DatadogAgentEnvelope::default()));
        event.datadog_mut().set_chunk(Some(DatadogChunkContext {
            priority: Some(SamplingPriority::AutoReject),
            origin: Some(String::new()),
            ..DatadogChunkContext::default()
        }));

        let mut issues = TraceConversionCounts::default();
        let proto = encode(&event, &mut issues);
        assert_eq!(
            proto.resource.as_ref().unwrap().service.as_deref(),
            Some("")
        );
        assert_eq!(
            proto.resource.as_ref().unwrap().schema_url.as_deref(),
            Some("")
        );
        assert_eq!(proto.scope.as_ref().unwrap().name.as_deref(), Some(""));
        assert_eq!(proto.scope.as_ref().unwrap().version.as_deref(), Some(""));
        assert!(proto.datadog.as_ref().unwrap().agent.is_some());
        let chunk = proto.datadog.as_ref().unwrap().chunk.as_ref().unwrap();
        assert_eq!(chunk.sampling_priority, Some(0));
        assert_eq!(chunk.origin.as_deref(), Some(""));
        assert_eq!(
            proto.spans[0].parent_span_id.as_deref(),
            Some(&[0, 0, 0, 0, 0, 0, 0, 2][..])
        );
        assert_eq!(
            proto.spans[0]
                .datadog
                .as_ref()
                .unwrap()
                .resource_name
                .as_deref(),
            Some("")
        );
        assert_eq!(
            proto.spans[0]
                .datadog
                .as_ref()
                .unwrap()
                .span_type
                .as_deref(),
            Some("")
        );

        let (decoded, _) = round_trip(&event);
        assert_eq!(decoded.resource().service.as_deref(), Some(""));
        assert_eq!(decoded.scope().name.as_deref(), Some(""));
        assert!(decoded.datadog().agent().is_some());
        assert_eq!(
            decoded.datadog().chunk().unwrap().priority,
            Some(SamplingPriority::AutoReject)
        );
        assert_eq!(decoded.spans()[0].parent_span_id, Some(span_id(2)));
        assert_eq!(
            decoded.spans()[0].datadog.resource_name.as_deref(),
            Some("")
        );
        assert_eq!(issues, TraceConversionCounts::default());

        let mut absent = TraceEvent::new(trace_id(2));
        absent.spans_mut().push(Span::new(span_id(3), "no parent"));
        let mut absent_proto_issues = TraceConversionCounts::default();
        let absent_proto = encode(&absent, &mut absent_proto_issues);
        assert!(absent_proto.spans[0].parent_span_id.is_none());
        let (decoded, _) = round_trip(&absent);
        assert!(decoded.resource().service.is_none());
        assert!(decoded.datadog().agent().is_none());
        assert!(decoded.datadog().chunk().is_none());
        assert_eq!(decoded.spans()[0].parent_span_id, None);

        let mut present_default = TraceEvent::new(trace_id(3));
        present_default
            .datadog_mut()
            .set_chunk(Some(DatadogChunkContext::default()));
        let mut issues = TraceConversionCounts::default();
        let proto = encode(&present_default, &mut issues);
        assert!(proto.datadog.as_ref().unwrap().chunk.is_some());
        let decoded = decode(proto, &mut issues).unwrap();
        assert_eq!(
            decoded.datadog().chunk(),
            Some(&DatadogChunkContext::default())
        );
    }

    #[test]
    fn recursive_values_keep_oneof_identity_and_float_bits() {
        let nan = f64::from_bits(0x7ff8_0000_0000_1234);
        let mut nested = AttrMap::new();
        nested.insert(
            KeyString::from("bytes"),
            AttrValue::Bytes(Bytes::from_static(b"x")),
        );
        nested.insert(KeyString::from("null"), AttrValue::Null);
        nested.insert(KeyString::from("nan"), AttrValue::Float(nan));
        let mut event = TraceEvent::new(trace_id(3));
        event.datadog_mut().set_agent(Some(DatadogAgentEnvelope {
            target_tps: -0.0,
            error_tps: -0.0,
            ..DatadogAgentEnvelope::default()
        }));
        let mut span = Span::new(span_id(3), "nested");
        span.attributes
            .insert("string", AttrValue::String("x".into()));
        span.attributes
            .insert("bytes", AttrValue::Bytes(Bytes::from_static(b"x")));
        span.attributes.insert("null", AttrValue::Null);
        span.attributes
            .insert("positive-zero", AttrValue::Float(0.0));
        span.attributes
            .insert("negative-zero", AttrValue::Float(-0.0));
        span.attributes
            .insert("nested", AttrValue::Map(nested.clone()));
        span.attributes.insert(
            "nested-array",
            AttrValue::Array(vec![AttrValue::Map(nested)]),
        );
        event.spans_mut().push(span);

        let mut issues = TraceConversionCounts::default();
        let proto = encode(&event, &mut issues);
        assert!(proto.spans[0].attributes["null"].kind.is_none());
        assert!(matches!(
            proto.spans[0].attributes["string"].kind,
            Some(wire::typed_trace_attribute_value::Kind::String(_))
        ));
        assert!(matches!(
            proto.spans[0].attributes["bytes"].kind,
            Some(wire::typed_trace_attribute_value::Kind::Bytes(_))
        ));

        let (decoded, _) = round_trip(&event);
        let decoded_agent = decoded.datadog().agent().unwrap();
        assert_eq!(decoded_agent.target_tps.to_bits(), (-0.0_f64).to_bits());
        assert_eq!(decoded_agent.error_tps.to_bits(), (-0.0_f64).to_bits());
        let attrs = &decoded.spans()[0].attributes;
        assert_eq!(attrs.get("string"), Some(&AttrValue::String("x".into())));
        assert_eq!(
            attrs.get("bytes"),
            Some(&AttrValue::Bytes(Bytes::from_static(b"x")))
        );
        assert_eq!(attrs.get("null"), Some(&AttrValue::Null));
        assert_eq!(attrs.get("positive-zero"), Some(&AttrValue::Float(0.0)));
        assert_eq!(attrs.get("negative-zero"), Some(&AttrValue::Float(-0.0)));
        let AttrValue::Map(nested) = attrs.get("nested").unwrap() else {
            panic!("nested map should retain its variant");
        };
        let AttrValue::Float(decoded_nan) = nested.get("nan").unwrap() else {
            panic!("nested NaN should remain a float");
        };
        assert_eq!(decoded_nan.to_bits(), nan.to_bits());
        let AttrValue::Array(values) = attrs.get("nested-array").unwrap() else {
            panic!("nested array should retain its variant");
        };
        assert!(matches!(values.as_slice(), [AttrValue::Map(_)]));
        assert_eq!(issues, TraceConversionCounts::default());
    }

    #[test]
    fn enum_escape_hatches_normalize_known_numbers_and_preserve_unknowns() {
        let mut event = TraceEvent::new(trace_id(4));
        let mut span = Span::new(span_id(4), "enum");
        span.kind = SpanKind::from_i32(2);
        span.status = SpanStatus::Error(String::new());
        span.flags = OtlpSpanFlags::from(0xfedc_ba98);
        span.links.push(SpanLink {
            trace_id: trace_id(5),
            span_id: span_id(6),
            trace_state: TraceState::from_raw("raw,invalid state"),
            flags: OtlpSpanFlags::from(0x8000_0001),
            attributes: Attributes::new(),
            dropped_attributes_count: DroppedCount::ZERO,
        });
        event.spans_mut().push(span);
        event.datadog_mut().set_chunk(Some(DatadogChunkContext {
            priority: Some(SamplingPriority::from_i32(-23)),
            ..DatadogChunkContext::default()
        }));

        let (decoded, _) = round_trip(&event);
        assert_eq!(decoded.spans()[0].kind, SpanKind::Server);
        assert_eq!(decoded.spans()[0].status, SpanStatus::Error(String::new()));
        assert_eq!(
            decoded.datadog().chunk().unwrap().priority,
            Some(SamplingPriority::from_i32(-23))
        );
        assert_eq!(decoded.spans()[0].flags.bits(), 0xfedc_ba98);
        assert_eq!(decoded.spans()[0].links[0].flags.bits(), 0x8000_0001);
        assert_eq!(
            decoded.spans()[0].links[0].trace_state.as_str(),
            "raw,invalid state"
        );

        let mut proto = encode(&event, &mut TraceConversionCounts::default());
        proto.spans[0].kind = 99;
        proto.spans[0].status_code = 77;
        proto.spans[0].status_message = "future status".into();
        proto
            .datadog
            .as_mut()
            .unwrap()
            .chunk
            .as_mut()
            .unwrap()
            .sampling_priority = Some(88);
        let mut issues = TraceConversionCounts::default();
        let decoded = decode(proto, &mut issues).unwrap();
        assert!(matches!(
            &decoded.spans()[0].kind,
            SpanKind::Other(kind) if kind.get() == 99
        ));
        assert!(matches!(
            &decoded.spans()[0].status,
            SpanStatus::Other(status)
                if status.code() == 77 && status.message() == "future status"
        ));
        assert!(matches!(
            decoded.datadog().chunk().unwrap().priority,
            Some(SamplingPriority::Other(priority)) if priority.get() == 88
        ));
        assert_eq!(issues, TraceConversionCounts::default());

        let mut proto = encode(&event, &mut TraceConversionCounts::default());
        proto.spans[0].status_code = SpanStatus::OK;
        proto.spans[0].status_message = "ignored".into();
        let mut issues = TraceConversionCounts::default();
        let decoded = decode(proto, &mut issues).unwrap();
        assert_eq!(decoded.spans()[0].status, SpanStatus::Ok);
        assert_eq!(issues.nonconforming_statuses, 1);
    }

    #[test]
    fn invalid_top_level_ids_reject_and_invalid_item_ids_drop_siblings_continue() {
        let mut proto = encode(
            &TraceEvent::new(trace_id(1)),
            &mut TraceConversionCounts::default(),
        );
        proto.trace_id = vec![0; 16];
        let mut issues = TraceConversionCounts::default();
        assert_eq!(
            decode(proto, &mut issues),
            Err(crate::event::DecodeError::InvalidTraceId)
        );

        let mut proto = encode(
            &TraceEvent::new(trace_id(1)),
            &mut TraceConversionCounts::default(),
        );
        proto.trace_id = vec![1; 15];
        assert_eq!(
            decode(proto, &mut issues),
            Err(crate::event::DecodeError::InvalidTraceId)
        );

        let mut event = TraceEvent::new(trace_id(1));
        event.spans_mut().push(Span::new(span_id(1), "good"));
        event
            .spans_mut()
            .push(Span::new(span_id(2), "bad-zero-span-id"));
        event
            .spans_mut()
            .push(Span::new(span_id(3), "bad-short-span-id"));
        let mut bad_parent = Span::new(span_id(12), "bad-parent-span-id");
        bad_parent.parent_span_id = Some(span_id(13));
        event.spans_mut().push(bad_parent);
        let mut link_holder = Span::new(span_id(4), "link-holder");
        link_holder.links.extend([
            SpanLink {
                trace_id: trace_id(9),
                span_id: span_id(9),
                trace_state: TraceState::default(),
                flags: OtlpSpanFlags::none(),
                attributes: Attributes::new(),
                dropped_attributes_count: DroppedCount::ZERO,
            },
            SpanLink {
                trace_id: trace_id(10),
                span_id: span_id(10),
                trace_state: TraceState::default(),
                flags: OtlpSpanFlags::none(),
                attributes: Attributes::new(),
                dropped_attributes_count: DroppedCount::ZERO,
            },
            SpanLink {
                trace_id: trace_id(11),
                span_id: span_id(11),
                trace_state: TraceState::default(),
                flags: OtlpSpanFlags::none(),
                attributes: Attributes::new(),
                dropped_attributes_count: DroppedCount::ZERO,
            },
        ]);
        event.spans_mut().push(link_holder);

        let mut proto = encode(&event, &mut TraceConversionCounts::default());
        proto.spans[1].span_id = vec![0; 8];
        proto.spans[2].span_id = vec![1; 7];
        proto.spans[3].parent_span_id = Some(vec![1; 7]);
        proto.spans[4].links[0].trace_id = vec![1; 15];
        proto.spans[4].links[1].span_id = vec![0; 8];
        let mut issues = TraceConversionCounts::default();
        let decoded = decode(proto, &mut issues).unwrap();
        assert_eq!(decoded.spans().len(), 2);
        assert_eq!(decoded.spans()[0].name, "good");
        assert_eq!(decoded.spans()[1].name, "link-holder");
        assert_eq!(decoded.spans()[1].links.len(), 1);
        assert_eq!(decoded.spans()[1].links[0].trace_id, trace_id(11));
        assert_eq!(decoded.spans()[1].dropped_links_count, DroppedCount::new(2));
        assert_eq!(issues.rejected_spans, 3);
        assert_eq!(issues.dropped_links, 2);
    }

    #[test]
    fn invalid_link_drops_saturate_the_in_band_count() {
        let mut event = TraceEvent::new(trace_id(6));
        let mut span = Span::new(span_id(6), "saturating links");
        span.dropped_links_count = DroppedCount::MAX;
        span.links.push(SpanLink {
            trace_id: trace_id(7),
            span_id: span_id(7),
            trace_state: TraceState::default(),
            flags: OtlpSpanFlags::none(),
            attributes: Attributes::new(),
            dropped_attributes_count: DroppedCount::ZERO,
        });
        event.spans_mut().push(span);

        let mut proto = encode(&event, &mut TraceConversionCounts::default());
        proto.spans[0].links[0].span_id = vec![0; 8];
        let mut issues = TraceConversionCounts::default();
        let decoded = decode(proto, &mut issues).unwrap();
        assert_eq!(decoded.spans()[0].dropped_links_count, DroppedCount::MAX);
        assert_eq!(issues.dropped_links, 1);
    }

    #[test]
    fn clamping_reports_and_epoch_event_time_encodes_as_zero() {
        let mut event = TraceEvent::new(trace_id(7));
        let mut early = Span::new(span_id(7), "early");
        early.start_time = Utc.timestamp_opt(-1, 0).single().unwrap();
        early.duration = Duration::new(u64::MAX, 1);
        early.events.push(SpanEvent {
            name: "epoch".into(),
            time: DateTime::<Utc>::UNIX_EPOCH,
            attributes: Attributes::new(),
            dropped_attributes_count: DroppedCount::ZERO,
        });
        let mut late = Span::new(span_id(8), "late");
        late.start_time = DateTime::<Utc>::MAX_UTC;
        event.spans_mut().extend([early, late]);

        let mut issues = TraceConversionCounts::default();
        let proto = encode(&event, &mut issues);
        assert_eq!(proto.spans[0].start_time_unix_nano, 0);
        assert_eq!(proto.spans[0].duration_nanos, u64::MAX);
        assert_eq!(proto.spans[0].events[0].time_unix_nano, 0);
        assert_eq!(proto.spans[1].start_time_unix_nano, u64::MAX);
        assert_eq!(issues.clamped_timestamps, 2);
        assert_eq!(issues.clamped_durations, 1);

        let decoded = decode(proto, &mut TraceConversionCounts::default()).unwrap();
        assert_eq!(decoded.spans()[0].start_time, DateTime::<Utc>::UNIX_EPOCH);
        assert_eq!(decoded.spans()[0].duration.as_nanos(), u128::from(u64::MAX));
        assert_eq!(decoded.spans()[1].start_time, at_nanos(u64::MAX));
        assert_eq!(
            decoded.spans()[0].events[0].time,
            DateTime::<Utc>::UNIX_EPOCH
        );
    }

    #[test]
    fn event_metadata_uses_existing_metadata_message() {
        let mut event = TraceEvent::new(trace_id(8));
        event.metadata_mut().set_trace_layout(TraceLayout::Datadog);
        event
            .metadata_mut()
            .set_source_id(Arc::new(ComponentKey::from("source")));
        event.metadata_mut().set_source_type("datadog_agent");
        event
            .metadata_mut()
            .set_datadog_api_key(Arc::from("secret"));
        event
            .metadata_mut()
            .set_upstream_id(Arc::new(OutputId::from(ComponentKey::from("transform"))));

        let (decoded, _) = round_trip(&event);
        assert_eq!(
            decoded.metadata().trace_layout(),
            Some(TraceLayout::Datadog)
        );
        assert_eq!(
            decoded
                .metadata()
                .source_id()
                .map(std::string::ToString::to_string)
                .as_deref(),
            Some("source")
        );
        assert_eq!(decoded.metadata().source_type(), Some("datadog_agent"));
        assert_eq!(
            decoded.metadata().datadog_api_key().as_deref(),
            Some("secret")
        );
        assert_eq!(
            decoded
                .metadata()
                .upstream_id()
                .unwrap()
                .component
                .to_string(),
            "transform"
        );
    }
}
