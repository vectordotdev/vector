use std::{
    collections::BTreeMap,
    io::Write,
    num::NonZeroUsize,
    sync::{Arc, Mutex},
};

use bytes::Bytes;
use datadog_proto::trace::events::encode_tracer_payload;
use prost::Message;
use snafu::Snafu;
use vector_lib::{
    event::{EventFinalizers, Finalizable},
    request_metadata::RequestMetadata,
    sink::PreparationError,
};
use vrl::event_path;

use super::{
    apm_stats::{Aggregator, compute_apm_stats},
    config::{DatadogTracesEndpoint, DatadogTracesEndpointConfiguration},
    dd_proto,
    service::TraceApiRequest,
    sink::PartitionKey,
};
use crate::{
    common::datadog::decode_u64_id,
    event::{Event, ObjectMap, TraceEvent, Value},
    sinks::util::{
        Compression, Compressor, IncrementalRequestBuilder,
        metadata::RequestMetadataBuilder,
        request_builder::{EncodedChunk, IncrementalPayloads},
    },
};

#[derive(Debug, Snafu)]
pub(crate) enum RequestBuilderError {
    #[snafu(display(
        "Building an APM stats request payload failed ({}, {})",
        message,
        reason
    ))]
    FailedToBuild {
        message: &'static str,
        reason: String,
        dropped_events: usize,
    },

    #[allow(dead_code)]
    #[snafu(display("Unsupported endpoint ({})", reason))]
    UnsupportedEndpoint {
        reason: String,
        dropped_events: usize,
    },
}

impl RequestBuilderError {
    pub(crate) fn into_parts(self) -> (&'static str, String, usize) {
        match self {
            Self::FailedToBuild {
                message,
                reason,
                dropped_events,
            } => (message, reason, dropped_events),
            Self::UnsupportedEndpoint {
                reason,
                dropped_events,
            } => ("unsupported endpoint", reason, dropped_events),
        }
    }
}

pub(super) struct DatadogTracesRequestBuilder {
    api_key: Arc<str>,
    endpoint_configuration: DatadogTracesEndpointConfiguration,
    compression: Compression,
    max_size: usize,
    /// Contains the Aggregated stats across a time window.
    stats_aggregator: Arc<Mutex<Aggregator>>,
    disable_apm_stats: bool,
}

impl DatadogTracesRequestBuilder {
    pub(super) const fn new(
        api_key: Arc<str>,
        endpoint_configuration: DatadogTracesEndpointConfiguration,
        compression: Compression,
        max_size: usize,
        stats_aggregator: Arc<Mutex<Aggregator>>,
        disable_apm_stats: bool,
    ) -> Self {
        Self {
            api_key,
            endpoint_configuration,
            compression,
            max_size,
            stats_aggregator,
            disable_apm_stats,
        }
    }
}

pub(crate) struct DDTracesMetadata {
    pub api_key: Arc<str>,
    pub endpoint: DatadogTracesEndpoint,
    pub uncompressed_size: usize,
    pub content_type: String,
}

impl IncrementalRequestBuilder<(PartitionKey, Vec<Event>)> for DatadogTracesRequestBuilder {
    type Metadata = (DDTracesMetadata, RequestMetadata);
    type Payload = Bytes;
    type Request = TraceApiRequest;
    type Error = RequestBuilderError;

    fn encode_events_incremental(
        &mut self,
        input: (PartitionKey, Vec<Event>),
    ) -> IncrementalPayloads<Self::Metadata, Self::Payload, Self::Error> {
        let (key, events) = input;
        let trace_events = events
            .into_iter()
            .filter_map(Event::try_into_trace)
            .collect::<Vec<TraceEvent>>();

        // Compute APM stats from the incoming events. The stats payloads are sent out
        // separately from the sink framework, by the thread `flush_apm_stats_thread()`
        if !self.disable_apm_stats {
            compute_apm_stats(&key, &self.stats_aggregator, &trace_events);
        }

        encode_traces(&key, trace_events, self.max_size)
            .into_iter()
            .map(|result| {
                let (payload, mut processed) = match result {
                    Ok(encoded) => encoded,
                    Err((error, finalizers)) => {
                        return EncodedChunk {
                            result: Err(PreparationError::Permanent(error)),
                            finalizers,
                        };
                    }
                };
                let finalizers = processed.take_finalizers();
                let metadata = DDTracesMetadata {
                    api_key: key
                        .api_key
                        .clone()
                        .unwrap_or_else(|| Arc::clone(&self.api_key)),
                    endpoint: DatadogTracesEndpoint::Traces,
                    uncompressed_size: payload.len(),
                    content_type: "application/x-protobuf".to_string(),
                };

                let builder = RequestMetadataBuilder::from_events(&processed);
                let mut compressor = Compressor::from(self.compression);
                let result = compressor
                    .write_all(&payload)
                    .and_then(|()| compressor.finish())
                    .map(|bytes| {
                        let bytes = bytes.freeze();
                        let bytes_len = NonZeroUsize::new(bytes.len())
                            .expect("payload should never be zero length");
                        ((metadata, builder.with_request_size(bytes_len)), bytes)
                    })
                    .map_err(|error| {
                        PreparationError::Transient(RequestBuilderError::FailedToBuild {
                            message: "Payload compression failed.",
                            reason: error.to_string(),
                            dropped_events: processed.len(),
                        })
                    });
                EncodedChunk { result, finalizers }
            })
            .collect()
    }

    fn build_request(
        &mut self,
        metadata: Self::Metadata,
        finalizers: EventFinalizers,
        payload: Self::Payload,
    ) -> Self::Request {
        build_request(
            metadata,
            finalizers,
            payload,
            self.compression,
            &self.endpoint_configuration,
        )
    }
}

/// Builds the `TraceApiRequest` from inputs.
///
/// # Arguments
///
/// * `metadata`                 - Tuple of Datadog traces specific metadata and the generic `RequestMetadata`.
/// * `finalizers`               - Finalizers owned by the request.
/// * `payload`                  - Compressed and encoded bytes to send.
/// * `compression`              - `Compression` used to reference the Content-Encoding header.
/// * `endpoint_configuration`   - Endpoint configuration to use when creating the HTTP requests.
pub(crate) fn build_request(
    metadata: (DDTracesMetadata, RequestMetadata),
    finalizers: EventFinalizers,
    payload: Bytes,
    compression: Compression,
    endpoint_configuration: &DatadogTracesEndpointConfiguration,
) -> TraceApiRequest {
    let (ddtraces_metadata, request_metadata) = metadata;
    let mut headers = BTreeMap::<String, String>::new();
    headers.insert("Content-Type".to_string(), ddtraces_metadata.content_type);
    headers.insert(
        "DD-API-KEY".to_string(),
        ddtraces_metadata.api_key.to_string(),
    );
    if let Some(ce) = compression.content_encoding() {
        headers.insert("Content-Encoding".to_string(), ce.to_string());
    }
    TraceApiRequest {
        body: payload,
        headers,
        finalizers,
        uri: endpoint_configuration.get_uri_for_endpoint(ddtraces_metadata.endpoint),
        uncompressed_size: ddtraces_metadata.uncompressed_size,
        metadata: request_metadata,
    }
}

/// An encoded payload and the trace events it contains.
type EncodeResult = Result<(Vec<u8>, Vec<TraceEvent>), (RequestBuilderError, EventFinalizers)>;

fn encode_traces(
    key: &PartitionKey,
    trace_events: Vec<TraceEvent>,
    max_size: usize,
) -> Vec<EncodeResult> {
    let mut results = Vec::new();
    let mut processed = Vec::new();
    let mut payload = build_empty_payload(key);

    for mut trace in trace_events {
        let mut encoded = encode_trace_chunk(key, &trace);

        loop {
            push_encoded(&mut payload, encoded);
            if payload.encoded_len() >= max_size {
                // take it back out
                encoded = pop_encoded(&mut payload, key.idx);
                if encoded_batch_is_empty(&payload, key.idx) {
                    // this individual trace is too big
                    results.push(Err((
                        RequestBuilderError::FailedToBuild {
                            message: "Dropped trace event",
                            reason: "Trace is larger than allowed payload size".into(),
                            dropped_events: 1,
                        },
                        trace.take_finalizers(),
                    )));

                    break;
                }
                // try with a fresh payload
                results.push(Ok((
                    payload.encode_to_vec(),
                    std::mem::take(&mut processed),
                )));
                payload = build_empty_payload(key);
            } else {
                processed.push(trace);
                break;
            }
        }
    }
    results.push(Ok((
        payload.encode_to_vec(),
        std::mem::take(&mut processed),
    )));
    results
}

enum EncodedTracerPayload {
    Legacy(dd_proto::TracerPayload),
    Idx(dd_proto::idx::TracerPayload),
}

fn encode_trace_chunk(key: &PartitionKey, trace: &TraceEvent) -> EncodedTracerPayload {
    if key.idx {
        let empty = ObjectMap::new();
        let map = trace.value().as_object().unwrap_or(&empty);
        EncodedTracerPayload::Idx(encode_tracer_payload(map))
    } else {
        EncodedTracerPayload::Legacy(encode_trace(trace))
    }
}

fn push_encoded(payload: &mut dd_proto::AgentPayload, encoded: EncodedTracerPayload) {
    match encoded {
        EncodedTracerPayload::Legacy(chunk) => payload.tracer_payloads.push(chunk),
        EncodedTracerPayload::Idx(chunk) => payload.idx_tracer_payloads.push(chunk),
    }
}

fn pop_encoded(payload: &mut dd_proto::AgentPayload, idx: bool) -> EncodedTracerPayload {
    if idx {
        EncodedTracerPayload::Idx(
            payload
                .idx_tracer_payloads
                .pop()
                .expect("encoded chunk was just pushed"),
        )
    } else {
        EncodedTracerPayload::Legacy(
            payload
                .tracer_payloads
                .pop()
                .expect("encoded chunk was just pushed"),
        )
    }
}

const fn encoded_batch_is_empty(payload: &dd_proto::AgentPayload, idx: bool) -> bool {
    if idx {
        payload.idx_tracer_payloads.is_empty()
    } else {
        payload.tracer_payloads.is_empty()
    }
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(clippy::cast_precision_loss, reason = "Sampling rates use f64.")]
fn build_empty_payload(key: &PartitionKey) -> dd_proto::AgentPayload {
    dd_proto::AgentPayload {
        host_name: key.hostname.clone().unwrap_or_default(),
        env: key.env.clone().unwrap_or_default(),
        tracer_payloads: vec![],
        // We only send tags at the Trace level
        tags: BTreeMap::new(),
        agent_version: key.agent_version.clone().unwrap_or_default(),
        target_tps: key.target_tps.map(|tps| tps as f64).unwrap_or_default(),
        error_tps: key.error_tps.map(|tps| tps as f64).unwrap_or_default(),
        rare_sampler_enabled: false,
        idx_tracer_payloads: vec![],
    }
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::cast_possible_truncation,
    reason = "Preserve wire priority conversion."
)]
fn encode_trace(trace: &TraceEvent) -> dd_proto::TracerPayload {
    let tags = trace
        .get(event_path!("tags"))
        .and_then(|m| m.as_object())
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.to_string(), v.to_string_lossy().into_owned()))
                .collect::<BTreeMap<String, String>>()
        })
        .unwrap_or_default();

    let spans = match trace.get(event_path!("spans")) {
        Some(Value::Array(v)) => v
            .iter()
            .filter_map(|s| s.as_object().map(convert_span))
            .collect(),
        _ => vec![],
    };

    let chunk = dd_proto::TraceChunk {
        priority: trace
            .get(event_path!("priority"))
            .and_then(|v| v.as_integer().map(|v| v as i32))
            // This should not happen for Datadog originated traces, but in case this field is not populated
            // we default to 1 (https://github.com/DataDog/datadog-agent/blob/eac2327/pkg/trace/sampler/sampler.go#L54-L55),
            // which is what the Datadog trace-agent is doing for OTLP originated traces, as per
            // https://github.com/DataDog/datadog-agent/blob/3ea2eb4/pkg/trace/api/otlp.go#L309.
            .unwrap_or(1i32),
        origin: trace
            .get(event_path!("origin"))
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_default(),
        dropped_trace: trace
            .get(event_path!("dropped"))
            .and_then(Value::as_boolean)
            .unwrap_or(false),
        spans,
        tags: tags.clone(),
    };

    dd_proto::TracerPayload {
        container_id: trace
            .get(event_path!("container_id"))
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_default(),
        language_name: trace
            .get(event_path!("language_name"))
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_default(),
        language_version: trace
            .get(event_path!("language_version"))
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_default(),
        tracer_version: trace
            .get(event_path!("tracer_version"))
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_default(),
        runtime_id: trace
            .get(event_path!("runtime_id"))
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_default(),
        chunks: vec![chunk],
        tags,
        env: trace
            .get(event_path!("env"))
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_default(),
        hostname: trace
            .get(event_path!("hostname"))
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_default(),
        app_version: trace
            .get(event_path!("app_version"))
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_default(),
        container_debug: None,
    }
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Preserve wire ID and error conversions."
)]
fn convert_span(span: &ObjectMap) -> dd_proto::Span {
    let trace_id = match span.get("trace_id") {
        Some(Value::Integer(val)) => *val,
        _ => 0,
    };
    let span_id = match span.get("span_id") {
        Some(Value::Integer(val)) => *val,
        _ => 0,
    };
    let parent_id = match span.get("parent_id") {
        Some(Value::Integer(val)) => *val,
        _ => 0,
    };
    let duration = match span.get("duration") {
        Some(Value::Integer(val)) => *val,
        _ => 0,
    };
    let error = match span.get("error") {
        Some(Value::Integer(val)) => *val,
        _ => 0,
    };
    let start = match span.get("start") {
        Some(Value::Timestamp(val)) => val.timestamp_nanos_opt().expect("Timestamp out of range"),
        _ => 0,
    };

    let meta = span
        .get("meta")
        .and_then(|m| m.as_object())
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.to_string(), v.to_string_lossy().into_owned()))
                .collect::<BTreeMap<String, String>>()
        })
        .unwrap_or_default();

    let meta_struct = span
        .get("meta_struct")
        .and_then(|m| m.as_object())
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.to_string(), v.coerce_to_bytes().into_iter().collect()))
                .collect::<BTreeMap<String, Vec<u8>>>()
        })
        .unwrap_or_default();

    let metrics = span
        .get("metrics")
        .and_then(|m| m.as_object())
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| {
                    if let Value::Float(f) = v {
                        Some((k.to_string(), f.into_inner()))
                    } else {
                        None
                    }
                })
                .collect::<BTreeMap<String, f64>>()
        })
        .unwrap_or_default();

    dd_proto::Span {
        service: span
            .get("service")
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_default(),
        name: span
            .get("name")
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_default(),
        resource: span
            .get("resource")
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_default(),
        r#type: span
            .get("type")
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_default(),
        trace_id: trace_id as u64,
        span_id: span_id as u64,
        parent_id: parent_id as u64,
        error: error as i32,
        start,
        duration,
        meta,
        metrics,
        meta_struct,
        span_links: span
            .get("span_links")
            .and_then(Value::as_array)
            .map(convert_span_links)
            .unwrap_or_default(),
        span_events: span
            .get("span_events")
            .and_then(Value::as_array)
            .map(convert_span_events)
            .unwrap_or_default(),
    }
}

fn convert_span_links(links: &[Value]) -> Vec<dd_proto::SpanLink> {
    links
        .iter()
        .filter_map(|link| link.as_object().map(convert_span_link))
        .collect()
}

fn convert_span_events(events: &[Value]) -> Vec<dd_proto::SpanEvent> {
    events
        .iter()
        .filter_map(|event| event.as_object().map(convert_span_event))
        .collect()
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Preserve wire flag conversion."
)]
fn convert_span_link(link: &ObjectMap) -> dd_proto::SpanLink {
    dd_proto::SpanLink {
        trace_id: u64_id_field(link, "trace_id"),
        trace_id_high: u64_id_field(link, "trace_id_high"),
        span_id: u64_id_field(link, "span_id"),
        attributes: string_map_field(link, "attributes"),
        tracestate: string_field(link, "tracestate"),
        flags: integer_field(link, "flags") as u32,
    }
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(clippy::cast_sign_loss, reason = "Preserve wire timestamp conversion.")]
fn convert_span_event(event: &ObjectMap) -> dd_proto::SpanEvent {
    dd_proto::SpanEvent {
        time_unix_nano: match event.get("time_unix_nano") {
            Some(Value::Timestamp(val)) => val.timestamp_nanos_opt().unwrap_or_default() as u64,
            Some(Value::Integer(val)) => *val as u64,
            _ => 0,
        },
        name: string_field(event, "name"),
        attributes: event
            .get("attributes")
            .and_then(Value::as_object)
            .map(encode_span_event_attributes)
            .unwrap_or_default(),
    }
}

fn encode_span_event_attributes(
    attrs: &ObjectMap,
) -> BTreeMap<String, dd_proto::AttributeAnyValue> {
    attrs
        .iter()
        .map(|(k, v)| (k.to_string(), encode_attribute_any_value(v)))
        .collect()
}

fn integer_field(object: &ObjectMap, key: &str) -> i64 {
    match object.get(key) {
        Some(Value::Integer(val)) => *val,
        _ => 0,
    }
}

fn u64_id_field(object: &ObjectMap, key: &str) -> u64 {
    object.get(key).map_or(0, decode_u64_id)
}

fn string_field(object: &ObjectMap, key: &str) -> String {
    object
        .get(key)
        .map(|v| v.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn string_map_field(object: &ObjectMap, key: &str) -> BTreeMap<String, String> {
    object
        .get(key)
        .and_then(Value::as_object)
        .map(object_to_string_map)
        .unwrap_or_default()
}

fn object_to_string_map(object: &ObjectMap) -> BTreeMap<String, String> {
    object
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string_lossy().into_owned()))
        .collect()
}

fn encode_attribute_any_value(value: &Value) -> dd_proto::AttributeAnyValue {
    use dd_proto::attribute_any_value::AttributeAnyValueType;

    match value {
        Value::Boolean(v) => dd_proto::AttributeAnyValue {
            r#type: AttributeAnyValueType::BoolValue as i32,
            bool_value: *v,
            ..Default::default()
        },
        Value::Integer(v) => dd_proto::AttributeAnyValue {
            r#type: AttributeAnyValueType::IntValue as i32,
            int_value: *v,
            ..Default::default()
        },
        Value::Float(v) => dd_proto::AttributeAnyValue {
            r#type: AttributeAnyValueType::DoubleValue as i32,
            double_value: v.into_inner(),
            ..Default::default()
        },
        Value::Array(values) => dd_proto::AttributeAnyValue {
            r#type: AttributeAnyValueType::ArrayValue as i32,
            array_value: Some(dd_proto::AttributeArray {
                values: values.iter().map(encode_attribute_array_value).collect(),
            }),
            ..Default::default()
        },
        other => dd_proto::AttributeAnyValue {
            r#type: AttributeAnyValueType::StringValue as i32,
            string_value: other.to_string_lossy().into_owned(),
            ..Default::default()
        },
    }
}

fn encode_attribute_array_value(value: &Value) -> dd_proto::AttributeArrayValue {
    use dd_proto::attribute_array_value::AttributeArrayValueType;

    match value {
        Value::Boolean(v) => dd_proto::AttributeArrayValue {
            r#type: AttributeArrayValueType::BoolValue as i32,
            bool_value: *v,
            ..Default::default()
        },
        Value::Integer(v) => dd_proto::AttributeArrayValue {
            r#type: AttributeArrayValueType::IntValue as i32,
            int_value: *v,
            ..Default::default()
        },
        Value::Float(v) => dd_proto::AttributeArrayValue {
            r#type: AttributeArrayValueType::DoubleValue as i32,
            double_value: v.into_inner(),
            ..Default::default()
        },
        other => dd_proto::AttributeArrayValue {
            r#type: AttributeArrayValueType::StringValue as i32,
            string_value: other.to_string_lossy().into_owned(),
            ..Default::default()
        },
    }
}

#[cfg(test)]
mod test {
    use proptest::prelude::*;
    use prost::Message;
    use vector_lib::event::TraceLayout;
    use vrl::{event_path, value};

    use super::{PartitionKey, convert_span_link, encode_traces};
    use crate::event::{LogEvent, ObjectMap, TraceEvent, Value};

    fn idx_partition_key() -> PartitionKey {
        PartitionKey {
            api_key: None,
            env: None,
            hostname: None,
            agent_version: None,
            target_tps: None,
            error_tps: None,
            idx: true,
        }
    }

    fn native_trace(fields: Value) -> TraceEvent {
        let mut trace = TraceEvent::default();
        trace
            .metadata_mut()
            .set_trace_layout(TraceLayout::DatadogIdx);
        *trace.value_mut() = fields;
        trace
    }

    fn legacy_partition_key() -> PartitionKey {
        PartitionKey {
            api_key: Some("x".repeat(128).into()),
            env: Some("production".into()),
            hostname: Some("foo.bar.baz.local".into()),
            agent_version: Some("1.2.3.4.5".into()),
            target_tps: None,
            error_tps: None,
            idx: false,
        }
    }

    fn agent_payload(bytes: &[u8]) -> super::super::dd_proto::AgentPayload {
        super::super::dd_proto::AgentPayload::decode(bytes).unwrap()
    }

    // We only care about the size of the incoming trace, so just populate a single tag field
    // that will be copied into the protobuf representation.
    fn trace_with_tag_of_len(key: &PartitionKey, len: usize) -> TraceEvent {
        let mut log = LogEvent::default();
        log.insert(event_path!("tags", "foo"), "x".repeat(len));
        let mut trace = TraceEvent::from(log);
        if key.idx {
            trace
                .metadata_mut()
                .set_trace_layout(TraceLayout::DatadogIdx);
        }
        trace
    }

    /// Encodes three traces whose middle one cannot fit in `max_size`, and checks that only it
    /// is dropped.
    fn assert_too_large_event_is_dropped(key: &PartitionKey, lengths: [usize; 3]) {
        let max_size = 1024;
        let traces = lengths
            .into_iter()
            .map(|len| trace_with_tag_of_len(key, len))
            .collect();

        let results = encode_traces(key, traces, max_size);
        assert_eq!(
            results
                .iter()
                .map(|result| result.as_ref().map(|(_, processed)| processed.len()).ok())
                .collect::<Vec<_>>(),
            [Some(1), None, Some(1)]
        );

        let expected_counts = if key.idx { (0, 1) } else { (1, 0) };
        for (encoded, _) in results.iter().flatten() {
            assert!(
                encoded.len() <= max_size,
                "encoded len {} longer than max size {max_size}",
                encoded.len()
            );
            let payload = agent_payload(encoded);
            assert_eq!(
                (
                    payload.tracer_payloads.len(),
                    payload.idx_tracer_payloads.len()
                ),
                expected_counts
            );
        }
    }

    proptest! {
        #[test]
        fn successfully_encode_payloads_smaller_than_max_size(
            // 476 is the experimentally determined size that will fill a payload after encoding and overhead
            lengths in proptest::collection::vec(16usize..476, 1usize..256),
        ) {
            let max_size = 1024;

            let key = legacy_partition_key();
            let traces = lengths
                .into_iter()
                .map(|len| trace_with_tag_of_len(&key, len))
                .collect();

            for result in encode_traces(&key, traces, max_size) {
                prop_assert!(result.is_ok());
                let (encoded, _processed) = result.unwrap();

                prop_assert!(
                    encoded.len() <= max_size,
                    "encoded len {} longer than max size {}",
                    encoded.len(),
                    max_size
                );
            }
        }
    }

    #[test]
    fn handles_too_large_events() {
        // 476 is experimentally determined to be too big to fit into a <1024 byte proto
        assert_too_large_event_is_dropped(&legacy_partition_key(), [128, 476, 128]);
    }

    #[test]
    fn encodes_span_link_hex_ids_above_i64_max() {
        let link = ObjectMap::from([
            ("trace_id".into(), Value::from("ffffffffffffffff")),
            ("trace_id_high".into(), Value::from("8000000000000000")),
            ("span_id".into(), Value::from("deadbeefcafebabe")),
        ]);
        assert_eq!(
            convert_span_link(&link),
            super::dd_proto::SpanLink {
                trace_id: u64::MAX,
                trace_id_high: 1u64 << 63,
                span_id: 0xdead_beef_cafe_babe,
                ..Default::default()
            }
        );
    }

    #[test]
    fn native_events_are_encoded_only_as_idx_payloads() {
        use datadog_proto::trace::events::decode_tracer_payload;

        let native = native_trace(value!({
            container_id: "container",
            origin: "lambda",
            payload_attributes: { agent: "payload" },
            tags: { agent: "tag", extra: "yes" },
            trace_id: "00000000000011110000000000002222",
            spans: [{
                service: "svc",
                name: "op",
                resource: "res",
                "type": "web",
                span_id: "0000000000000007",
                parent_id: "0000000000000000",
                error: true,
                kind: "server",
                attributes: { flag: true },
            }],
        }));
        let (bytes, processed) = encode_traces(&idx_partition_key(), vec![native], 1024 * 1024)
            .pop()
            .unwrap()
            .unwrap();
        assert_eq!(processed.len(), 1);
        let payload = agent_payload(bytes.as_slice());
        assert_eq!(payload.tracer_payloads.len(), 0);
        let idx_payload = &payload.idx_tracer_payloads[0];
        assert_eq!(idx_payload.chunks.len(), 1);
        assert!(idx_payload.chunks[0].spans[0].error);
        assert_eq!(
            idx_payload.chunks[0].trace_id,
            super::super::dd_proto::idx::join_trace_id(0x1111, 0x2222)
        );
        let decoded =
            decode_tracer_payload(payload.idx_tracer_payloads.into_iter().next().unwrap()).unwrap();
        let span = decoded[0].get("spans").unwrap().as_array().unwrap()[0]
            .as_object()
            .unwrap();
        assert_eq!(span.get("error").unwrap(), &Value::from(true));
        assert_eq!(span.get("attributes").unwrap(), &value!({ flag: true }));
        assert_eq!(
            decoded[0].get("trace_id").unwrap(),
            &Value::from("00000000000011110000000000002222")
        );
        assert_eq!(
            decoded[0].get("payload_attributes").unwrap(),
            &value!({ agent: "payload", extra: "yes" })
        );
    }

    fn sample_legacy_tracer_payload() -> super::dd_proto::TracerPayload {
        use std::collections::BTreeMap;

        super::dd_proto::TracerPayload {
            container_id: "container".into(),
            language_name: "rust".into(),
            env: "tracer-env".into(),
            hostname: "tracer-host".into(),
            tags: BTreeMap::from([
                ("payload-only".into(), "from-payload".into()),
                ("shared".into(), "payload-val".into()),
            ]),
            chunks: vec![super::dd_proto::TraceChunk {
                priority: 2,
                origin: "lambda".into(),
                tags: BTreeMap::from([
                    ("chunk-only".into(), "from-chunk".into()),
                    ("_dd.p.dm".into(), "-4".into()),
                ]),
                spans: vec![super::dd_proto::Span {
                    service: "svc".into(),
                    name: "op".into(),
                    resource: "res".into(),
                    r#type: "web".into(),
                    trace_id: 0x2222,
                    span_id: 7,
                    parent_id: 0,
                    start: 1_000,
                    duration: 50,
                    error: 1,
                    meta: BTreeMap::from([
                        ("env".into(), "prod".into()),
                        ("version".into(), "1.0".into()),
                        ("component".into(), "http".into()),
                        ("span.kind".into(), "server".into()),
                        ("_dd.p.tid".into(), "0000000000001111".into()),
                        ("foo".into(), "bar".into()),
                    ]),
                    metrics: BTreeMap::from([("score".into(), 1.5)]),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn legacy_tracer_payload_decoded_to_native_round_trips_as_idx_payload() {
        use datadog_proto::trace::events::{decode_legacy_tracer_payload, decode_tracer_payload};

        let mut map = decode_legacy_tracer_payload(sample_legacy_tracer_payload())
            .into_iter()
            .next()
            .unwrap();
        // Attach AgentPayload.tags the way `enrich_trace_event` does.
        map.insert(
            "tags".into(),
            value!({ shared: "agent-val", "agent-only": "from-agent" }),
        );
        let native = native_trace(Value::Object(map));

        let (bytes, processed) = encode_traces(&idx_partition_key(), vec![native], 1024 * 1024)
            .pop()
            .unwrap()
            .unwrap();
        assert_eq!(processed.len(), 1);

        let payload = agent_payload(bytes.as_slice());
        assert_eq!(payload.tracer_payloads.len(), 0);
        assert_eq!(payload.idx_tracer_payloads.len(), 1);

        let decoded =
            decode_tracer_payload(payload.idx_tracer_payloads.into_iter().next().unwrap()).unwrap();
        assert_eq!(decoded.len(), 1);
        let event = &decoded[0];
        assert_eq!(
            event.get("payload_env").unwrap(),
            &Value::from("tracer-env")
        );
        assert_eq!(
            event.get("payload_hostname").unwrap(),
            &Value::from("tracer-host")
        );
        assert_eq!(
            event.get("attributes").unwrap(),
            &value!({ "chunk-only": "from-chunk" })
        );
        // `payload_attributes` keep their value on collision; `tags` fill missing keys.
        assert_eq!(
            event.get("payload_attributes").unwrap(),
            &value!({
                "payload-only": "from-payload",
                shared: "payload-val",
                "agent-only": "from-agent",
            })
        );
        assert_eq!(event.get("sampling_mechanism").unwrap(), &Value::from(4));
        assert_eq!(
            event.get("trace_id").unwrap(),
            &Value::from("00000000000011110000000000002222")
        );
        let span = event.get("spans").unwrap().as_array().unwrap()[0]
            .as_object()
            .unwrap();
        assert_eq!(span.get("error").unwrap(), &Value::from(true));
        assert_eq!(span.get("env").unwrap(), &Value::from("prod"));
        assert_eq!(span.get("version").unwrap(), &Value::from("1.0"));
        assert_eq!(span.get("component").unwrap(), &Value::from("http"));
        assert_eq!(span.get("kind").unwrap(), &Value::from("server"));
        assert_eq!(
            span.get("attributes").unwrap(),
            &value!({ foo: "bar", score: 1.5 })
        );
    }

    #[test]
    fn idx_traces_split_and_drop_when_they_exceed_the_payload_limit() {
        assert_too_large_event_is_dropped(&idx_partition_key(), [32, 8_000, 32]);
    }
}
