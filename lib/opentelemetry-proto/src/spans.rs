use chrono::{DateTime, TimeZone, Utc};
use vector_core::event::{Event, TraceEvent, TraceLayout};
use vrl::{
    event_path,
    value::{ObjectMap, Value},
};

use super::{
    common::{duplicated_size, encoded_len_or_zero, kv_list_into_value, to_hex},
    proto::{
        resource::v1::Resource,
        trace::v1::{
            ResourceSpans, Span, Status as SpanStatus,
            span::{Event as SpanEvent, Link},
        },
    },
};

pub const TRACE_ID_KEY: &str = "trace_id";
pub const SPAN_ID_KEY: &str = "span_id";
pub const DROPPED_ATTRIBUTES_COUNT_KEY: &str = "dropped_attributes_count";
pub const RESOURCE_KEY: &str = "resources";
pub const ATTRIBUTES_KEY: &str = "attributes";

impl ResourceSpans {
    /// Returns the encoded bytes of resource data that [`Self::into_event_iter`] copies into its
    /// events.
    ///
    /// OTLP encodes the resource once per group, but each span event receives its own copy.
    /// Compare this against a limit before conversion.
    #[must_use]
    pub fn expanded_metadata_size(&self) -> usize {
        let span_count = self
            .scope_spans
            .iter()
            .fold(0, |total: usize, scope_spans| {
                total.saturating_add(scope_spans.spans.len())
            });
        duplicated_size(encoded_len_or_zero(self.resource.as_ref()), span_count)
    }

    pub fn into_event_iter(self) -> impl Iterator<Item = Event> {
        let resource = self.resource;
        let now = Utc::now();

        self.scope_spans
            .into_iter()
            .flat_map(|instrumentation_library_spans| instrumentation_library_spans.spans)
            .map(move |span| {
                ResourceSpan {
                    resource: resource.clone(),
                    span,
                }
                .into_event(now)
            })
    }
}

struct ResourceSpan {
    resource: Option<Resource>,
    span: Span,
}

// Unlike log events(log body + metadata), trace spans are just metadata, so we don't handle log_namespace here,
// insert all attributes into log root, just like what datadog_agent/traces does.
impl ResourceSpan {
    fn into_event(self, now: DateTime<Utc>) -> Event {
        let mut trace = TraceEvent::default();
        trace
            .metadata_mut()
            .set_trace_layout(TraceLayout::OtelFlattened);
        let span = self.span;
        trace.insert(
            event_path!(TRACE_ID_KEY),
            Value::from(to_hex(&span.trace_id)),
        );
        trace.insert(event_path!(SPAN_ID_KEY), Value::from(to_hex(&span.span_id)));
        trace.insert(event_path!("trace_state"), span.trace_state);
        trace.insert(
            event_path!("parent_span_id"),
            Value::from(to_hex(&span.parent_span_id)),
        );
        trace.insert(event_path!("name"), span.name);
        trace.insert(event_path!("kind"), span.kind);
        // https://github.com/vectordotdev/vector/issues/23659
        #[allow(
            clippy::cast_possible_wrap,
            reason = "preserve existing unsigned OTLP timestamp conversion; out-of-range handling is deferred"
        )]
        trace.insert(
            event_path!("start_time_unix_nano"),
            Value::from(Utc.timestamp_nanos(span.start_time_unix_nano as i64)),
        );
        // https://github.com/vectordotdev/vector/issues/23659
        #[allow(
            clippy::cast_possible_wrap,
            reason = "preserve existing unsigned OTLP timestamp conversion; out-of-range handling is deferred"
        )]
        trace.insert(
            event_path!("end_time_unix_nano"),
            Value::from(Utc.timestamp_nanos(span.end_time_unix_nano as i64)),
        );
        if !span.attributes.is_empty() {
            trace.insert(
                event_path!(ATTRIBUTES_KEY),
                kv_list_into_value(span.attributes),
            );
        }
        trace.insert(
            event_path!(DROPPED_ATTRIBUTES_COUNT_KEY),
            Value::from(span.dropped_attributes_count),
        );
        if !span.events.is_empty() {
            trace.insert(
                event_path!("events"),
                Value::Array(span.events.into_iter().map(Into::into).collect()),
            );
        }
        trace.insert(
            event_path!("dropped_events_count"),
            Value::from(span.dropped_events_count),
        );
        if !span.links.is_empty() {
            trace.insert(
                event_path!("links"),
                Value::Array(span.links.into_iter().map(Into::into).collect()),
            );
        }
        trace.insert(
            event_path!("dropped_links_count"),
            Value::from(span.dropped_links_count),
        );
        trace.insert(event_path!("status"), Value::from(span.status));
        if let Some(resource) = self.resource
            && !resource.attributes.is_empty()
        {
            trace.insert(
                event_path!(RESOURCE_KEY),
                kv_list_into_value(resource.attributes),
            );
        }
        trace.insert(event_path!("ingest_timestamp"), Value::from(now));
        trace.into()
    }
}

impl From<SpanEvent> for Value {
    fn from(ev: SpanEvent) -> Self {
        let mut obj = ObjectMap::new();
        obj.insert("name".into(), ev.name.into());
        // https://github.com/vectordotdev/vector/issues/23659
        #[allow(
            clippy::cast_possible_wrap,
            reason = "preserve existing unsigned OTLP timestamp conversion; out-of-range handling is deferred"
        )]
        obj.insert(
            "time_unix_nano".into(),
            Value::Timestamp(Utc.timestamp_nanos(ev.time_unix_nano as i64)),
        );
        obj.insert("attributes".into(), kv_list_into_value(ev.attributes));
        obj.insert(
            "dropped_attributes_count".into(),
            Value::Integer(i64::from(ev.dropped_attributes_count)),
        );
        Value::Object(obj)
    }
}

impl From<Link> for Value {
    fn from(link: Link) -> Self {
        let mut obj = ObjectMap::new();
        obj.insert("trace_id".into(), Value::from(to_hex(&link.trace_id)));
        obj.insert("span_id".into(), Value::from(to_hex(&link.span_id)));
        obj.insert("trace_state".into(), link.trace_state.into());
        obj.insert("attributes".into(), kv_list_into_value(link.attributes));
        obj.insert(
            "dropped_attributes_count".into(),
            Value::Integer(i64::from(link.dropped_attributes_count)),
        );
        Value::Object(obj)
    }
}

impl From<SpanStatus> for Value {
    fn from(status: SpanStatus) -> Self {
        let mut obj = ObjectMap::new();
        obj.insert("message".into(), status.message.into());
        obj.insert("code".into(), status.code.into());
        Value::Object(obj)
    }
}

#[cfg(test)]
mod tests {
    use prost::Message;

    use super::*;
    use crate::proto::{
        common::v1::{AnyValue, KeyValue, any_value::Value as PBValue},
        trace::v1::ScopeSpans,
    };

    #[test]
    fn expanded_metadata_size_counts_resource_per_span() {
        let resource = Resource {
            attributes: vec![KeyValue {
                key: "host".to_owned(),
                value: Some(AnyValue {
                    value: Some(PBValue::StringValue("x".repeat(1024))),
                }),
            }],
            ..Default::default()
        };
        let resource_len = resource.encoded_len();
        let resource_spans = ResourceSpans {
            resource: Some(resource),
            scope_spans: vec![
                ScopeSpans {
                    spans: vec![Span::default(); 2],
                    ..Default::default()
                },
                ScopeSpans {
                    spans: vec![Span::default(); 3],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        assert_eq!(resource_spans.expanded_metadata_size(), 5 * resource_len);
    }
}
