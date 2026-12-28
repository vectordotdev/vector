use bytes::BytesMut;
use opentelemetry_proto::logs::{LogsRequestBuilder, ResourceLog, log_event_to_export_request};
use opentelemetry_proto::metrics::metric_event_to_export_request;
use opentelemetry_proto::proto::{
    DESCRIPTOR_BYTES, LOGS_REQUEST_MESSAGE_TYPE, METRICS_REQUEST_MESSAGE_TYPE,
    RESOURCE_LOGS_JSON_FIELD, RESOURCE_METRICS_JSON_FIELD, RESOURCE_SPANS_JSON_FIELD,
    TRACES_REQUEST_MESSAGE_TYPE,
};
use prost::Message;
use tokio_util::codec::Encoder;
#[cfg(feature = "typed-trace")]
use vector_common::internal_event::{ComponentEventsDropped, UNINTENTIONAL, emit};
use vector_config_macros::configurable_component;
use vector_core::{
    config::DataType,
    event::{Event, LogEvent},
    schema,
};
use vrl::{event_path, protobuf::encode::Options};

use crate::encoding::ProtobufSerializer;
#[cfg(feature = "typed-trace")]
use crate::internal_events::{OtlpTraceConversionError, drops_span};

/// Config used to build an `OtlpSerializer`.
#[configurable_component]
#[derive(Debug, Clone, Default)]
pub struct OtlpSerializerConfig {
    // No configuration options needed - OTLP serialization is opinionated
}

impl OtlpSerializerConfig {
    /// Build the `OtlpSerializer` from this configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if the bundled OTLP descriptor set cannot be decoded or does not contain
    /// the logs, metrics, or traces export request message types.
    pub fn build(&self) -> Result<OtlpSerializer, crate::encoding::BuildError> {
        OtlpSerializer::new()
    }

    /// The data type of events that are accepted by `OtlpSerializer`.
    #[must_use]
    pub fn input_type(&self) -> DataType {
        DataType::all_bits()
    }

    /// The schema required by the serializer.
    #[must_use]
    pub fn schema_requirement(&self) -> schema::Requirement {
        schema::Requirement::empty()
    }
}

/// Serializer that converts an `Event` to bytes using the OTLP (OpenTelemetry Protocol) protobuf format.
///
/// This serializer encodes events using the OTLP protobuf specification, which is the recommended
/// encoding format for OpenTelemetry data. The output is suitable for sending to OTLP-compatible
/// endpoints with `content-type: application/x-protobuf`.
///
/// # Implementation approach
///
/// This serializer converts Vector's internal event representation to the appropriate OTLP message type.
/// Events that already have the OTLP structure are encoded as they are, based on the top-level field:
/// - `resourceLogs` → `ExportLogsServiceRequest`
/// - `resourceMetrics` → `ExportMetricsServiceRequest`
/// - `resourceSpans` → `ExportTraceServiceRequest`
///
/// The first field in this list that the event has is used, and all other event fields are
/// not encoded.
///
/// Native Vector logs and metrics are converted to `ExportLogsServiceRequest` and
/// `ExportMetricsServiceRequest`. The conversions are the inverse of what the `opentelemetry`
/// source does when decoding, ensuring round-trip compatibility.
///
/// When the `typed-trace` feature is enabled, trace events, including native traces (one
/// flattened span from the `opentelemetry` source without `use_otlp_decoding`), are converted
/// through the typed trace model. Callers that opt in via [`Self::set_allow_empty_trace_output`]
/// receive zero bytes when every span is rejected; other callers receive an encode error.
#[derive(Debug, Clone)]
#[allow(dead_code)] // Fields will be used once encoding is implemented
pub struct OtlpSerializer {
    logs_descriptor: ProtobufSerializer,
    metrics_descriptor: ProtobufSerializer,
    traces_descriptor: ProtobufSerializer,
    options: Options,
    #[cfg(feature = "typed-trace")]
    trace_reporter: OtlpTraceReporter,
    #[cfg(feature = "typed-trace")]
    allow_empty_trace_output: bool,
}

impl OtlpSerializer {
    /// Creates a new OTLP serializer with the appropriate message descriptors.
    ///
    /// # Errors
    ///
    /// Returns an error if the bundled OTLP descriptor set cannot be decoded or does not contain
    /// the logs, metrics, or traces export request message types.
    pub fn new() -> vector_common::Result<Self> {
        let options = Options {
            use_json_names: true,
            allow_lossy_string_coercion: true,
        };

        let logs_descriptor = ProtobufSerializer::new_from_bytes(
            DESCRIPTOR_BYTES,
            LOGS_REQUEST_MESSAGE_TYPE,
            &options,
        )?;

        let metrics_descriptor = ProtobufSerializer::new_from_bytes(
            DESCRIPTOR_BYTES,
            METRICS_REQUEST_MESSAGE_TYPE,
            &options,
        )?;

        let traces_descriptor = ProtobufSerializer::new_from_bytes(
            DESCRIPTOR_BYTES,
            TRACES_REQUEST_MESSAGE_TYPE,
            &options,
        )?;

        Ok(Self {
            logs_descriptor,
            metrics_descriptor,
            traces_descriptor,
            options,
            #[cfg(feature = "typed-trace")]
            trace_reporter: OtlpTraceReporter::default(),
            #[cfg(feature = "typed-trace")]
            allow_empty_trace_output: false,
        })
    }

    /// Allows a trace whose spans are all rejected to encode to zero bytes instead of returning
    /// an error.
    ///
    /// Temporary RFC 25329 Stage 2 scaffolding: only batching sinks that skip empty bodies and
    /// adjust their counts (currently `http`) should opt in; other sinks get an encode error so
    /// they never publish empty records. Removed once Stage 3/4 moves conversion before batching.
    #[cfg(feature = "typed-trace")]
    pub const fn set_allow_empty_trace_output(&mut self, allow: bool) {
        self.allow_empty_trace_output = allow;
    }

    #[cfg(feature = "typed-trace")]
    pub(in crate::encoding) fn defer_span_discards(&mut self) {
        self.trace_reporter.deferred_discards = Some(0);
    }

    #[cfg(feature = "typed-trace")]
    pub(in crate::encoding) fn finish_span_discards(&mut self, encoded: bool) {
        let count = self.trace_reporter.deferred_discards.take().unwrap_or(0);
        if encoded && count > 0 {
            emit_span_discards(count);
        }
    }

    fn log_descriptor(&mut self, log: &LogEvent) -> Option<&mut ProtobufSerializer> {
        if log.contains(event_path!(RESOURCE_LOGS_JSON_FIELD)) {
            Some(&mut self.logs_descriptor)
        } else if log.contains(event_path!(RESOURCE_METRICS_JSON_FIELD)) {
            // Preformatted OTLP metrics are stored in a Vector log event.
            Some(&mut self.metrics_descriptor)
        } else if log.contains(event_path!(RESOURCE_SPANS_JSON_FIELD)) {
            // Logs can contain preformatted OTLP traces, for example when read as JSON.
            Some(&mut self.traces_descriptor)
        } else {
            None
        }
    }

    pub(crate) fn encode_batch(
        &mut self,
        events: impl IntoIterator<Item = Event>,
        buffer: &mut BytesMut,
    ) -> vector_common::Result<()> {
        let mut pending = LogsRequestBuilder::default();
        for event in events {
            match event {
                Event::Log(log) => {
                    if let Some(descriptor) = self.log_descriptor(&log) {
                        pending.encode_and_clear(buffer)?;
                        descriptor.encode(Event::Log(log), buffer)?;
                    } else {
                        pending.push_log(ResourceLog::from_log_event(log));
                    }
                }
                event => {
                    pending.encode_and_clear(buffer)?;
                    self.encode(event, buffer)?;
                }
            }
        }
        pending.encode_and_clear(buffer)?;
        Ok(())
    }
}

impl Encoder<Event> for OtlpSerializer {
    type Error = vector_common::Error;

    fn encode(&mut self, event: Event, buffer: &mut BytesMut) -> Result<(), Self::Error> {
        match event {
            Event::Log(log) => {
                if let Some(descriptor) = self.log_descriptor(&log) {
                    descriptor.encode(Event::Log(log), buffer)
                } else {
                    let request = log_event_to_export_request(log);
                    request.encode(buffer).map_err(Into::into)
                }
            }
            #[cfg(feature = "typed-trace")]
            Event::Trace(trace) => encode_typed_trace(
                trace,
                buffer,
                &mut self.trace_reporter,
                self.allow_empty_trace_output,
            ),
            #[cfg(not(feature = "typed-trace"))]
            Event::Trace(trace) => {
                if trace.contains(event_path!(RESOURCE_SPANS_JSON_FIELD)) {
                    self.traces_descriptor.encode(Event::Trace(trace), buffer)
                } else {
                    Err(format!(
                        "Trace event does not contain OTLP top-level field ({RESOURCE_SPANS_JSON_FIELD})",
                    )
                        .into())
                }
            }
            Event::Metric(metric) => {
                let request = metric_event_to_export_request(metric)?;
                request.encode(buffer).map_err(Into::into)
            }
        }
    }
}

/// Encodes a trace through the typed model (RFC 25329).
///
/// Reported conversion issues do not fail the event while accepted spans remain. When every span
/// is rejected, callers that opted in via `allow_empty_trace_output` receive `Ok(())` with zero
/// bytes written (and span discards recorded here); other callers receive an `Err` without
/// recording span discards so `Encoder`'s `EncoderSerializeError` counts the dropped event once.
#[cfg(feature = "typed-trace")]
fn encode_typed_trace(
    trace: vector_core::event::TraceEvent,
    buffer: &mut BytesMut,
    reporter: &mut OtlpTraceReporter,
    allow_empty_trace_output: bool,
) -> vector_common::Result<()> {
    use opentelemetry_proto::{
        proto::collector::trace::v1::ExportTraceServiceRequest, typed_trace::legacy_to_typed,
    };

    let mut event_reporter = EventTraceReporter::default();
    let events = legacy_to_typed(trace, &mut event_reporter)?;
    if events.is_empty() {
        if allow_empty_trace_output {
            reporter.record_discards(event_reporter.discards);
            return Ok(());
        }
        // Returning Err lets `EncoderSerializeError` emit the single dropped-event metric.
        return Err("Trace event has no spans that can be encoded as OTLP.".into());
    }
    // Sinks take finalizers before encoding, so dropping these releases nothing early.
    let (request, _finalizers) =
        ExportTraceServiceRequest::from_events(events, &mut event_reporter);
    reporter.record_discards(event_reporter.discards);
    request.encode(buffer).map_err(Into::into)
}

/// Reports typed-trace conversion issues while encoding continues.
#[cfg(feature = "typed-trace")]
#[derive(Clone, Debug, Default)]
struct OtlpTraceReporter {
    deferred_discards: Option<usize>,
}

#[cfg(feature = "typed-trace")]
impl OtlpTraceReporter {
    fn record_discards(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        match &mut self.deferred_discards {
            Some(total) => *total += count,
            None => emit_span_discards(count),
        }
    }
}

/// Per-event reporter that emits error metrics immediately and buffers span-discard counts until
/// `encode_typed_trace` knows whether the event will return `Ok` or `Err`.
#[cfg(feature = "typed-trace")]
#[derive(Default)]
struct EventTraceReporter {
    discards: usize,
}

#[cfg(feature = "typed-trace")]
impl vector_core::event::typed_trace::TraceConversionReporter for EventTraceReporter {
    fn report(&mut self, issue: vector_core::event::typed_trace::TraceConversionIssue<'_>) {
        if drops_span(&issue) {
            self.discards += 1;
        }
        emit(OtlpTraceConversionError { issue });
    }
}

#[cfg(feature = "typed-trace")]
fn emit_span_discards(count: usize) {
    emit(ComponentEventsDropped::<UNINTENTIONAL> {
        count,
        reason: "Dropped a span while encoding an OTLP trace.",
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use opentelemetry_proto::proto::collector::metrics::v1::ExportMetricsServiceRequest;
    use vector_core::event::{Metric, MetricKind, MetricTags, MetricValue, metric::Bucket};

    // `into_event_iter` always wraps attributes in `Some(MetricTags)` (via `build_metric_tags`),
    // even when there are none, so a tag-less input compares unequal to its round-tripped output
    // unless we give it the same empty-but-present tag set up front.
    fn with_empty_tags(metric: Metric) -> Metric {
        metric.with_tags(Some(MetricTags::default()))
    }

    fn round_trip_metric(metric: Metric) -> Metric {
        let mut serializer = OtlpSerializer::new().unwrap();
        let mut buffer = BytesMut::new();
        serializer
            .encode(Event::Metric(metric), &mut buffer)
            .expect("encode should succeed");

        let request =
            ExportMetricsServiceRequest::decode(buffer.freeze()).expect("decode should succeed");
        let mut events: Vec<Event> = request
            .resource_metrics
            .into_iter()
            .flat_map(opentelemetry_proto::proto::metrics::v1::ResourceMetrics::into_event_iter)
            .collect();

        assert_eq!(events.len(), 1);
        match events.remove(0) {
            Event::Metric(metric) => metric,
            other => panic!("expected a metric event, got {other:?}"),
        }
    }

    #[test]
    fn round_trip_counter() {
        let metric = with_empty_tags(
            Metric::new(
                "requests",
                MetricKind::Incremental,
                MetricValue::Counter { value: 42.0 },
            )
            .with_timestamp(Some(Utc.timestamp_nanos(1_000_000_000))),
        );

        assert_eq!(metric.clone(), round_trip_metric(metric));
    }

    #[test]
    fn native_log_round_trips_through_otlp_source_decoding() {
        use opentelemetry_proto::proto::collector::logs::v1::ExportLogsServiceRequest;
        use vector_core::{config::LogNamespace, event::LogEvent};

        let mut log = LogEvent::from("disk full");
        log.insert(event_path!("host"), "web-1");
        log.insert(event_path!("timestamp"), Utc.timestamp_nanos(1_000_000_000));

        let mut buffer = BytesMut::new();
        OtlpSerializer::new()
            .unwrap()
            .encode(Event::Log(log), &mut buffer)
            .expect("native log must be converted, not rejected");

        let request = ExportLogsServiceRequest::decode(buffer.freeze()).unwrap();
        let mut events: Vec<Event> = request
            .resource_logs
            .into_iter()
            .flat_map(|logs| logs.into_event_iter(LogNamespace::Legacy))
            .collect();
        assert_eq!(events.len(), 1);
        let decoded = events.remove(0).into_log();
        assert_eq!(decoded["message"], "disk full".into());
        assert_eq!(decoded["attributes.host"], "web-1".into());
        assert_eq!(
            decoded["timestamp"],
            Utc.timestamp_nanos(1_000_000_000).into()
        );
    }

    #[test]
    fn round_trip_gauge() {
        let metric = with_empty_tags(
            Metric::new(
                "cpu_usage",
                MetricKind::Absolute,
                MetricValue::Gauge { value: 12.5 },
            )
            .with_timestamp(Some(Utc.timestamp_nanos(1_000_000_000))),
        );

        assert_eq!(metric.clone(), round_trip_metric(metric));
    }

    #[test]
    fn round_trip_aggregated_histogram() {
        let metric = with_empty_tags(
            Metric::new(
                "latency",
                MetricKind::Absolute,
                MetricValue::AggregatedHistogram {
                    buckets: vec![
                        Bucket {
                            upper_limit: 1.0,
                            count: 1,
                        },
                        Bucket {
                            upper_limit: 2.0,
                            count: 2,
                        },
                        Bucket {
                            upper_limit: f64::INFINITY,
                            count: 3,
                        },
                    ],
                    count: 6,
                    sum: Some(10.0),
                },
            )
            .with_timestamp(Some(Utc.timestamp_nanos(1_000_000_000))),
        );

        assert_eq!(metric.clone(), round_trip_metric(metric));
    }

    /// OTLP's `sum` is optional, so a histogram reporting none encodes with the field unset and
    /// decodes back to the same thing. Substituting a zero on the way out would manufacture a
    /// measurement that the producer never made.
    #[test]
    fn round_trip_aggregated_histogram_without_sum() {
        let metric = with_empty_tags(
            Metric::new(
                "latency",
                MetricKind::Absolute,
                MetricValue::AggregatedHistogram {
                    buckets: vec![
                        Bucket {
                            upper_limit: 1.0,
                            count: 1,
                        },
                        Bucket {
                            upper_limit: f64::INFINITY,
                            count: 2,
                        },
                    ],
                    count: 3,
                    sum: None,
                },
            )
            .with_timestamp(Some(Utc.timestamp_nanos(1_000_000_000))),
        );

        assert_eq!(metric.clone(), round_trip_metric(metric));
    }

    #[test]
    fn round_trip_aggregated_summary() {
        let metric = with_empty_tags(
            Metric::new(
                "response_time",
                MetricKind::Absolute,
                MetricValue::AggregatedSummary {
                    quantiles: vec![
                        vector_core::event::metric::Quantile {
                            quantile: 0.5,
                            value: 10.0,
                        },
                        vector_core::event::metric::Quantile {
                            quantile: 0.99,
                            value: 20.0,
                        },
                    ],
                    count: 100,
                    sum: 1000.0,
                },
            )
            .with_timestamp(Some(Utc.timestamp_nanos(1_000_000_000))),
        );

        assert_eq!(metric.clone(), round_trip_metric(metric));
    }

    #[test]
    fn unsupported_metric_values_return_err() {
        let mut serializer = OtlpSerializer::new().unwrap();
        let mut buffer = BytesMut::new();

        let set_metric = Metric::new(
            "unique_users",
            MetricKind::Incremental,
            MetricValue::Set {
                values: std::iter::once("a".to_string()).collect(),
            },
        );
        assert!(
            serializer
                .encode(Event::Metric(set_metric), &mut buffer)
                .is_err()
        );

        let distribution_metric = Metric::new(
            "latencies",
            MetricKind::Incremental,
            MetricValue::Distribution {
                samples: Vec::new(),
                statistic: vector_core::event::metric::StatisticKind::Histogram,
            },
        );
        assert!(
            serializer
                .encode(Event::Metric(distribution_metric), &mut buffer)
                .is_err()
        );
    }

    #[cfg(feature = "typed-trace")]
    mod native_traces {
        use opentelemetry_proto::proto::collector::trace::v1::ExportTraceServiceRequest;
        use opentelemetry_proto::proto::{
            common::v1::{AnyValue, KeyValue, any_value::Value as PBValue},
            resource::v1::Resource,
            trace::v1::{ResourceSpans, ScopeSpans, Span},
        };
        use vector_core::event::{TraceEvent, TraceLayout};

        use super::*;

        const TRACE_ID: [u8; 16] = [1; 16];
        const SPAN_ID: [u8; 8] = [2; 8];

        /// Decode one span the way the `opentelemetry` source does without
        /// `use_otlp_decoding`, giving a flattened native trace event.
        fn flattened_trace(trace_id: &[u8], end_time_unix_nano: u64) -> Event {
            let resource_spans = ResourceSpans {
                resource: Some(Resource {
                    attributes: vec![KeyValue {
                        key: "service.name".into(),
                        value: Some(AnyValue {
                            value: Some(PBValue::StringValue("checkout".into())),
                        }),
                    }],
                    ..Default::default()
                }),
                scope_spans: vec![ScopeSpans {
                    scope: None,
                    spans: vec![Span {
                        trace_id: trace_id.to_vec(),
                        span_id: SPAN_ID.to_vec(),
                        name: "GET /cart".into(),
                        kind: 2,
                        start_time_unix_nano: 1_000,
                        end_time_unix_nano,
                        ..Default::default()
                    }],
                    schema_url: String::new(),
                }],
                schema_url: String::new(),
            };
            let mut events: Vec<Event> = resource_spans.into_event_iter().collect();
            assert_eq!(events.len(), 1);
            events.remove(0)
        }

        fn capture_metrics(encode: impl FnOnce()) -> Vec<vector_core::event::Metric> {
            vector_core::metrics::init_test();
            let controller = vector_core::metrics::Controller::get().unwrap();
            controller.reset();
            encode();
            controller.capture_metrics()
        }

        #[test]
        fn flattened_trace_is_converted() {
            let mut buffer = BytesMut::new();
            OtlpSerializer::new()
                .unwrap()
                .encode(flattened_trace(&TRACE_ID, 2_000), &mut buffer)
                .expect("native trace must be converted, not rejected");

            let request = ExportTraceServiceRequest::decode(buffer.freeze()).unwrap();
            assert_eq!(request.resource_spans.len(), 1);
            let resource_spans = &request.resource_spans[0];
            let resource = resource_spans.resource.as_ref().unwrap();
            assert_eq!(resource.attributes[0].key, "service.name");
            let spans = &resource_spans.scope_spans[0].spans;
            assert_eq!(spans.len(), 1);
            assert_eq!(spans[0].trace_id, TRACE_ID);
            assert_eq!(spans[0].span_id, SPAN_ID);
            assert_eq!(spans[0].name, "GET /cart");
            assert_eq!(spans[0].kind, 2);
            assert_eq!(spans[0].start_time_unix_nano, 1_000);
            assert_eq!(spans[0].end_time_unix_nano, 2_000);
        }

        #[test]
        fn trace_with_only_rejected_spans_encodes_nothing_when_opted_in() {
            let mut buffer = BytesMut::new();
            let metrics = capture_metrics(|| {
                let mut serializer = OtlpSerializer::new().unwrap();
                serializer.set_allow_empty_trace_output(true);
                serializer
                    .encode(flattened_trace(&[0; 16], 2_000), &mut buffer)
                    .expect("rejected spans are omitted when caller opts in");
            });
            assert!(buffer.is_empty());
            assert!(
                metrics.iter().any(|metric| {
                    metric.name() == "component_errors_total"
                        && metric.tag_matches("error_code", "invalid_trace_id")
                }),
                "expected invalid_trace_id in {metrics:?}"
            );
            assert!(
                metrics.iter().any(|metric| {
                    metric.name() == "component_discarded_events_total"
                        && metric.tag_matches("intentional", "false")
                }),
                "expected the empty trace to count as a discarded event in {metrics:?}"
            );
        }

        #[test]
        fn trace_with_only_rejected_spans_errors_by_default_and_counts_discard_once() {
            use crate::encoding::{Encoder as CodecEncoder, Serializer};

            let mut encoder =
                CodecEncoder::<()>::new(Serializer::Otlp(OtlpSerializer::new().unwrap()));
            let mut buffer = BytesMut::new();
            let metrics = capture_metrics(|| {
                let err = encoder
                    .encode(flattened_trace(&[0; 16], 2_000), &mut buffer)
                    .expect_err("callers that do not opt in must get an encode error");
                assert!(err.to_string().contains("no spans"), "{err}");
            });
            assert!(buffer.is_empty());
            let discarded: f64 = metrics
                .iter()
                .filter(|metric| metric.name() == "component_discarded_events_total")
                .map(|metric| match metric.value() {
                    vector_core::event::MetricValue::Counter { value } => *value,
                    other => panic!("unexpected metric value {other:?}"),
                })
                .sum();
            assert_eq!(
                discarded, 1.0,
                "expected exactly one discard from EncoderSerializeError, got {metrics:?}"
            );
        }

        #[test]
        fn length_delimited_framing_is_skipped_when_opted_in_trace_encodes_nothing() {
            use crate::encoding::{
                Encoder as CodecEncoder, Framer, LengthDelimitedEncoder, Serializer,
            };

            let mut encoder = CodecEncoder::<Framer>::new(
                Framer::LengthDelimited(LengthDelimitedEncoder::default()),
                Serializer::Otlp(OtlpSerializer::new().unwrap()),
            );
            encoder.set_allow_empty_otlp_trace_output(true);

            let mut buffer = BytesMut::new();
            encoder
                .encode(flattened_trace(&[0; 16], 2_000), &mut buffer)
                .expect("opted-in empty trace succeeds");
            assert!(
                buffer.is_empty(),
                "framer must not emit a zero-length prefix for empty OTLP output"
            );

            // Non-trace events that serialize to zero bytes (e.g. an empty `resourceLogs`
            // envelope) must still be framed normally.
            let mut empty_log = vector_core::event::LogEvent::default();
            empty_log.insert(
                event_path!(RESOURCE_LOGS_JSON_FIELD),
                vrl::value::Value::Array(Vec::new()),
            );
            encoder
                .encode(Event::Log(empty_log), &mut buffer)
                .expect("empty resourceLogs envelope succeeds");
            assert_eq!(
                buffer.as_ref(),
                &[0, 0, 0, 0],
                "empty OTLP log envelope must keep its length-delimited frame"
            );
        }

        #[test]
        fn reversed_timestamps_are_reported_and_the_span_is_still_encoded() {
            let mut buffer = BytesMut::new();
            let metrics = capture_metrics(|| {
                OtlpSerializer::new()
                    .unwrap()
                    .encode(flattened_trace(&TRACE_ID, 500), &mut buffer)
                    .expect("a clamped span is still encoded");
            });

            let request = ExportTraceServiceRequest::decode(buffer.freeze()).unwrap();
            let span = &request.resource_spans[0].scope_spans[0].spans[0];
            assert_eq!(span.start_time_unix_nano, 1_000);
            assert_eq!(span.end_time_unix_nano, 1_000);
            assert!(
                metrics.iter().any(|metric| {
                    metric.name() == "component_errors_total"
                        && metric.tag_matches("error_code", "reversed_span_timestamps")
                }),
                "expected reversed_span_timestamps in {metrics:?}"
            );
            assert!(
                metrics
                    .iter()
                    .all(|metric| metric.name() != "component_discarded_events_total"),
                "a delivered span is not a discarded event: {metrics:?}"
            );
        }

        #[test]
        fn datadog_trace_is_an_error() {
            let mut trace = TraceEvent::default();
            trace.insert(event_path!("spans"), vrl::value::Value::Array(Vec::new()));
            trace.metadata_mut().set_trace_layout(TraceLayout::Datadog);

            let mut buffer = BytesMut::new();
            let error = OtlpSerializer::new()
                .unwrap()
                .encode(Event::Trace(trace), &mut buffer)
                .expect_err("a Datadog trace is not an OTLP layout");
            assert!(
                error.to_string().contains("not a recognized OTLP layout"),
                "{error}"
            );
            assert!(buffer.is_empty());
        }
    }
}

/// A rejected span must not fail encoding of its accepted siblings.
#[cfg(all(test, feature = "typed-trace"))]
mod typed_trace_tests {
    use bytes::BytesMut;
    use opentelemetry_proto::proto::collector::trace::v1::ExportTraceServiceRequest;
    use prost::Message;
    use tokio_util::codec::Encoder;
    use vector_core::event::{Event, TraceEvent, TraceLayout};
    use vrl::{event_path, value::ObjectMap, value::Value};

    use super::OtlpSerializer;

    fn raw_id(value: u128, len: usize) -> Value {
        let bytes = value.to_be_bytes();
        Value::Bytes(bytes[16 - len..].to_vec().into())
    }

    fn span(name: &str, trace: u128, span_id: u64) -> Value {
        Value::Object(ObjectMap::from([
            ("traceId".into(), raw_id(trace, 16)),
            ("spanId".into(), raw_id(u128::from(span_id), 8)),
            ("name".into(), Value::from(name)),
        ]))
    }

    fn envelope(spans: Vec<Value>) -> TraceEvent {
        let scope = Value::Object(ObjectMap::from([("spans".into(), Value::Array(spans))]));
        let resource = Value::Object(ObjectMap::from([(
            "scopeSpans".into(),
            Value::Array(vec![scope]),
        )]));
        let mut event = TraceEvent::default();
        event
            .metadata_mut()
            .set_trace_layout(TraceLayout::OtlpResourceSpans);
        event.insert(event_path!("resourceSpans"), Value::Array(vec![resource]));
        event
    }

    fn encode(event: TraceEvent) -> vector_common::Result<ExportTraceServiceRequest> {
        let mut serializer = OtlpSerializer::new()?;
        let mut buffer = BytesMut::new();
        serializer.encode(Event::Trace(event), &mut buffer)?;
        Ok(ExportTraceServiceRequest::decode(buffer.freeze())?)
    }

    fn span_names(request: &ExportTraceServiceRequest) -> Vec<&str> {
        request
            .resource_spans
            .iter()
            .flat_map(|resource| &resource.scope_spans)
            .flat_map(|scope| &scope.spans)
            .map(|span| span.name.as_str())
            .collect()
    }

    fn counter<'a>(
        metrics: &'a [vector_core::event::Metric],
        name: &str,
    ) -> Option<(&'a vector_core::event::Metric, f64)> {
        let metric = metrics.iter().find(|metric| metric.name() == name)?;
        let vector_core::event::MetricValue::Counter { value } = metric.value() else {
            panic!("{name} is a counter");
        };
        Some((metric, *value))
    }

    fn reset_metrics() -> &'static vector_core::metrics::Controller {
        use vector_core::metrics::{Controller, init_test};

        init_test();
        let controller = Controller::get().expect("metrics controller");
        controller.reset();
        controller
    }

    #[test]
    fn encodes_accepted_spans_when_a_sibling_span_is_rejected() {
        let request = encode(envelope(vec![span("kept", 1, 1), span("dropped", 0, 2)]))
            .expect("a rejected sibling leaves the accepted span encodable");

        assert_eq!(span_names(&request), ["kept"]);
    }

    #[test]
    fn counts_a_rejected_span_as_an_error_and_a_discarded_span() {
        let controller = reset_metrics();
        let request = encode(envelope(vec![span("kept", 1, 1), span("dropped", 0, 2)]))
            .expect("a rejected sibling leaves the accepted span encodable");
        assert_eq!(span_names(&request), ["kept"]);

        let metrics = controller.capture_metrics();
        let (error, value) = counter(&metrics, "component_errors_total")
            .expect("rejected span increments component_errors_total");
        let tags = error.tags().expect("component_errors_total has tags");
        assert_eq!(tags.get("error_code"), Some("invalid_trace_id"));
        assert_eq!(tags.get("error_type"), Some("conversion_failed"));
        assert_eq!(tags.get("stage"), Some("sending"));
        assert!((value - 1.0).abs() < f64::EPSILON);
        let (_, discarded) = counter(&metrics, "component_discarded_events_total")
            .expect("rejected span increments component_discarded_events_total");
        assert!((discarded - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn counts_a_malformed_grouping_as_a_discarded_span() {
        let controller = reset_metrics();
        let mut event = envelope(vec![span("kept", 1, 1)]);
        let Some(Value::Array(resources)) = event.get_mut(event_path!("resourceSpans")) else {
            panic!("envelope has a resourceSpans array");
        };
        resources.push(Value::from(42));

        let request = encode(event).expect("a malformed grouping leaves its sibling encodable");
        assert_eq!(span_names(&request), ["kept"]);

        let metrics = controller.capture_metrics();
        let (error, value) = counter(&metrics, "component_errors_total")
            .expect("malformed grouping increments component_errors_total");
        assert_eq!(
            error.tags().and_then(|tags| tags.get("error_code")),
            Some("discarded_span")
        );
        assert!((value - 1.0).abs() < f64::EPSILON);
        let (_, discarded) = counter(&metrics, "component_discarded_events_total")
            .expect("malformed grouping increments component_discarded_events_total");
        assert!((discarded - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn records_an_unmapped_field_without_dropping_the_span() {
        let controller = reset_metrics();
        let mut kept = span("kept", 1, 1);
        let Value::Object(fields) = &mut kept else {
            panic!("span is an object");
        };
        fields.insert("not_a_field".into(), Value::from(true));

        let request =
            encode(envelope(vec![kept])).expect("an unmapped field leaves the span encodable");
        assert_eq!(span_names(&request), ["kept"]);

        let metrics = controller.capture_metrics();
        let (error, value) = counter(&metrics, "component_errors_total")
            .expect("unmapped field increments component_errors_total");
        assert_eq!(
            error.tags().and_then(|tags| tags.get("error_code")),
            Some("legacy_layout_error")
        );
        assert!((value - 1.0).abs() < f64::EPSILON);
        assert!(counter(&metrics, "component_discarded_events_total").is_none());
    }

    #[test]
    fn returns_ok_when_every_span_is_rejected_and_opted_in() {
        let mut serializer = OtlpSerializer::new().unwrap();
        serializer.set_allow_empty_trace_output(true);
        let mut buffer = BytesMut::new();
        serializer
            .encode(
                Event::Trace(envelope(vec![span("dropped", 0, 1)])),
                &mut buffer,
            )
            .expect("rejecting every span consumes the event without failing when opted in");
        assert!(buffer.is_empty());
    }

    #[test]
    fn returns_err_when_every_span_is_rejected_without_opt_in() {
        assert!(encode(envelope(vec![span("dropped", 0, 1)])).is_err());
    }

    #[test]
    fn returns_err_when_the_legacy_layout_is_not_otlp() {
        let mut event = TraceEvent::default();
        event.metadata_mut().set_trace_layout(TraceLayout::Datadog);
        event.insert(event_path!("trace_id"), Value::from("1"));

        assert!(encode(event).is_err());
    }
}
