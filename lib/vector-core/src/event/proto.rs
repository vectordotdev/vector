use std::{collections::BTreeMap, sync::Arc};

use chrono::TimeZone;
use ordered_float::NotNan;
use uuid::Uuid;

use super::metric::{
    NativeHistogramBuckets, NativeHistogramCount, NativeHistogramResetHint, NativeHistogramSpan,
};
use super::{MetricTags, WithMetadata};
use crate::{event, metrics::AgentDDSketch};
use native_histogram::{Count, ResetHint, ZeroCount};

#[allow(warnings, clippy::all)]
mod proto_event {
    include!(concat!(env!("OUT_DIR"), "/event.rs"));
}
/// Protobuf descriptors for the native event wire model and its imports.
pub const FILE_DESCRIPTOR_SET: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/event_descriptor.bin"));
pub use event_wrapper::Event;
pub use metric::Value as MetricValue;
pub use proto_event::*;
use vrl::value::{ObjectMap, Value as VrlValue};

use super::EventFinalizers;
use super::metadata::Inner;
use super::ser::DecodeError;
use super::{EventMetadata, array, metric::MetricSketch};

fn require_variant<T>(value: Option<T>) -> Result<T, DecodeError> {
    value.ok_or(DecodeError::UnrecognizedEventVariant)
}

impl event_array::Events {
    // We can't use the standard `From` traits here because the actual
    // type of `LogArray` and `TraceArray` are the same.
    fn from_logs(logs: array::LogArray) -> Self {
        let logs = logs.into_iter().map(Into::into).collect();
        Self::Logs(LogArray { logs })
    }

    fn from_metrics(metrics: array::MetricArray) -> Self {
        let metrics = metrics.into_iter().map(Into::into).collect();
        Self::Metrics(MetricArray { metrics })
    }

    fn from_traces(traces: array::TraceArray) -> Self {
        let traces = traces.into_iter().map(Into::into).collect();
        Self::Traces(TraceArray { traces })
    }
}

impl From<array::EventArray> for EventArray {
    fn from(events: array::EventArray) -> Self {
        let events = Some(match events {
            array::EventArray::Logs(array) => event_array::Events::from_logs(array),
            array::EventArray::Metrics(array) => event_array::Events::from_metrics(array),
            array::EventArray::Traces(array) => event_array::Events::from_traces(array),
        });
        Self { events }
    }
}

impl TryFrom<EventArray> for array::EventArray {
    type Error = DecodeError;

    fn try_from(events: EventArray) -> Result<Self, Self::Error> {
        match require_variant(events.events)? {
            event_array::Events::Logs(logs) => Ok(Self::Logs(
                logs.logs
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, _>>()?,
            )),
            event_array::Events::Metrics(metrics) => Ok(Self::Metrics(
                metrics
                    .metrics
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, _>>()?,
            )),
            event_array::Events::Traces(traces) => Ok(Self::Traces(
                traces
                    .traces
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, _>>()?,
            )),
        }
    }
}

impl From<Event> for EventWrapper {
    fn from(event: Event) -> Self {
        Self { event: Some(event) }
    }
}

impl From<Log> for Event {
    fn from(log: Log) -> Self {
        Self::Log(log)
    }
}

impl From<Metric> for Event {
    fn from(metric: Metric) -> Self {
        Self::Metric(metric)
    }
}

impl From<Trace> for Event {
    fn from(trace: Trace) -> Self {
        Self::Trace(trace)
    }
}

impl TryFrom<Log> for super::LogEvent {
    type Error = DecodeError;

    #[allow(deprecated)]
    fn try_from(log: Log) -> Result<Self, Self::Error> {
        let metadata = decode_event_metadata(log.metadata_full, log.metadata)?;

        if let Some(value) = log.value {
            Ok(Self::from_parts(
                decode_value(value)?.unwrap_or(VrlValue::Null),
                metadata,
            ))
        } else {
            // This is for backwards compatibility. Only `value` should be set
            let mut fields = ObjectMap::new();
            for (k, v) in log.fields {
                if let Some(value) = decode_value(v)? {
                    fields.insert(k.into(), value);
                }
            }

            Ok(Self::from_map(fields, metadata))
        }
    }
}

impl TryFrom<Trace> for super::TraceEvent {
    type Error = DecodeError;

    fn try_from(trace: Trace) -> Result<Self, Self::Error> {
        #[allow(deprecated)]
        let metadata = decode_event_metadata(trace.metadata_full, trace.metadata)?;

        let mut fields = ObjectMap::new();
        for (k, v) in trace.fields {
            if let Some(value) = decode_value(v)? {
                fields.insert(k.into(), value);
            }
        }

        Ok(Self::from(super::LogEvent::from_map(fields, metadata)))
    }
}

impl TryFrom<MetricValue> for super::MetricValue {
    type Error = DecodeError;

    #[allow(deprecated)]
    fn try_from(value: MetricValue) -> Result<Self, Self::Error> {
        Ok(match value {
            MetricValue::Counter(counter) => Self::Counter {
                value: counter.value,
            },
            MetricValue::Gauge(gauge) => Self::Gauge { value: gauge.value },
            MetricValue::Set(set) => Self::Set {
                values: set.values.into_iter().collect(),
            },
            MetricValue::Distribution1(dist) => Self::Distribution {
                statistic: dist.statistic().into(),
                samples: super::metric::zip_samples(dist.values, dist.sample_rates),
            },
            MetricValue::Distribution2(dist) => Self::Distribution {
                statistic: dist.statistic().into(),
                samples: dist.samples.into_iter().map(Into::into).collect(),
            },
            // Versions 1 and 2 have no way to encode an absent sum, so whatever they carry was
            // reported by the source.
            MetricValue::AggregatedHistogram1(hist) => Self::AggregatedHistogram {
                buckets: super::metric::zip_buckets(
                    hist.buckets,
                    hist.counts.iter().map(|h| u64::from(*h)),
                ),
                count: u64::from(hist.count),
                sum: Some(hist.sum),
            },
            MetricValue::AggregatedHistogram2(hist) => Self::AggregatedHistogram {
                buckets: hist.buckets.into_iter().map(Into::into).collect(),
                count: u64::from(hist.count),
                sum: Some(hist.sum),
            },
            MetricValue::AggregatedHistogram3(hist) => Self::AggregatedHistogram {
                buckets: hist.buckets.into_iter().map(Into::into).collect(),
                count: hist.count,
                sum: (!hist.sum_missing).then_some(hist.sum),
            },
            MetricValue::AggregatedSummary1(summary) => Self::AggregatedSummary {
                quantiles: super::metric::zip_quantiles(summary.quantiles, summary.values),
                count: u64::from(summary.count),
                sum: summary.sum,
            },
            MetricValue::AggregatedSummary2(summary) => Self::AggregatedSummary {
                quantiles: summary.quantiles.into_iter().map(Into::into).collect(),
                count: u64::from(summary.count),
                sum: summary.sum,
            },
            MetricValue::AggregatedSummary3(summary) => Self::AggregatedSummary {
                quantiles: summary.quantiles.into_iter().map(Into::into).collect(),
                count: summary.count,
                sum: summary.sum,
            },
            MetricValue::Sketch(sketch) => match require_variant(sketch.sketch)? {
                sketch::Sketch::AgentDdSketch(ddsketch) => Self::Sketch {
                    sketch: ddsketch.try_into()?,
                },
            },
            MetricValue::NativeHistogram(h) => Self::NativeHistogram(Box::new((*h).into())),
        })
    }
}

impl From<NativeHistogram> for super::metric::NativeHistogram {
    fn from(h: NativeHistogram) -> Self {
        let count = match h.count {
            Some(Count::CountInt(v)) => NativeHistogramCount::Integer(v),
            Some(Count::CountFloat(v)) => NativeHistogramCount::Float(v),
            None => NativeHistogramCount::Integer(0),
        };
        let zero_count = match h.zero_count {
            Some(ZeroCount::ZeroCountInt(v)) => NativeHistogramCount::Integer(v),
            Some(ZeroCount::ZeroCountFloat(v)) => NativeHistogramCount::Float(v),
            None => NativeHistogramCount::Integer(0),
        };
        let positive_buckets = if !h.positive_deltas.is_empty() {
            NativeHistogramBuckets::IntegerDeltas(h.positive_deltas)
        } else if !h.positive_counts.is_empty() {
            NativeHistogramBuckets::FloatCounts(h.positive_counts)
        } else if count.is_float() {
            NativeHistogramBuckets::FloatCounts(Vec::new())
        } else {
            NativeHistogramBuckets::IntegerDeltas(Vec::new())
        };
        let negative_buckets = if !h.negative_deltas.is_empty() {
            NativeHistogramBuckets::IntegerDeltas(h.negative_deltas)
        } else if !h.negative_counts.is_empty() {
            NativeHistogramBuckets::FloatCounts(h.negative_counts)
        } else if count.is_float() {
            NativeHistogramBuckets::FloatCounts(Vec::new())
        } else {
            NativeHistogramBuckets::IntegerDeltas(Vec::new())
        };
        let reset_hint = match ResetHint::try_from(h.reset_hint).unwrap_or(ResetHint::Unknown) {
            ResetHint::Unknown => NativeHistogramResetHint::Unknown,
            ResetHint::Yes => NativeHistogramResetHint::Yes,
            ResetHint::No => NativeHistogramResetHint::No,
            ResetHint::Gauge => NativeHistogramResetHint::Gauge,
        };

        Self {
            count,
            sum: h.sum,
            schema: h.schema,
            zero_threshold: h.zero_threshold,
            zero_count,
            positive_spans: h
                .positive_spans
                .into_iter()
                .map(|s| NativeHistogramSpan {
                    offset: s.offset,
                    length: s.length,
                })
                .collect(),
            positive_buckets,
            negative_spans: h
                .negative_spans
                .into_iter()
                .map(|s| NativeHistogramSpan {
                    offset: s.offset,
                    length: s.length,
                })
                .collect(),
            negative_buckets,
            reset_hint,
        }
    }
}

impl From<super::metric::NativeHistogram> for NativeHistogram {
    fn from(histogram: super::metric::NativeHistogram) -> Self {
        let super::metric::NativeHistogram {
            count,
            sum,
            schema,
            zero_threshold,
            zero_count,
            positive_spans,
            positive_buckets,
            negative_spans,
            negative_buckets,
            reset_hint,
        } = histogram;
        let proto_count = match count {
            NativeHistogramCount::Integer(v) => Count::CountInt(v),
            NativeHistogramCount::Float(v) => Count::CountFloat(v),
        };
        let proto_zero_count = match zero_count {
            NativeHistogramCount::Integer(v) => ZeroCount::ZeroCountInt(v),
            NativeHistogramCount::Float(v) => ZeroCount::ZeroCountFloat(v),
        };
        let proto_reset_hint = match reset_hint {
            NativeHistogramResetHint::Unknown => ResetHint::Unknown,
            NativeHistogramResetHint::Yes => ResetHint::Yes,
            NativeHistogramResetHint::No => ResetHint::No,
            NativeHistogramResetHint::Gauge => ResetHint::Gauge,
        };
        let (positive_deltas, positive_counts) = match positive_buckets {
            NativeHistogramBuckets::IntegerDeltas(d) => (d, Vec::new()),
            NativeHistogramBuckets::FloatCounts(c) => (Vec::new(), c),
        };
        let (negative_deltas, negative_counts) = match negative_buckets {
            NativeHistogramBuckets::IntegerDeltas(d) => (d, Vec::new()),
            NativeHistogramBuckets::FloatCounts(c) => (Vec::new(), c),
        };

        Self {
            count: Some(proto_count),
            sum,
            schema,
            zero_threshold,
            zero_count: Some(proto_zero_count),
            positive_spans: positive_spans
                .into_iter()
                .map(|s| native_histogram::BucketSpan {
                    offset: s.offset,
                    length: s.length,
                })
                .collect(),
            positive_deltas,
            positive_counts,
            negative_spans: negative_spans
                .into_iter()
                .map(|s| native_histogram::BucketSpan {
                    offset: s.offset,
                    length: s.length,
                })
                .collect(),
            negative_deltas,
            negative_counts,
            reset_hint: proto_reset_hint as i32,
        }
    }
}

impl TryFrom<Metric> for super::Metric {
    type Error = DecodeError;

    #[allow(deprecated)]
    fn try_from(metric: Metric) -> Result<Self, Self::Error> {
        let kind = match metric.kind() {
            metric::Kind::Incremental => super::MetricKind::Incremental,
            metric::Kind::Absolute => super::MetricKind::Absolute,
        };

        let name = metric.name;

        let namespace = metric
            .namespace_v2
            .or_else(|| (!metric.namespace.is_empty()).then_some(metric.namespace));

        let timestamp = metric
            .timestamp
            .as_ref()
            .map(decode_timestamp)
            .transpose()?;

        let mut tags = MetricTags(
            metric
                .tags_v2
                .into_iter()
                .map(|(tag, values)| {
                    (
                        tag,
                        values
                            .values
                            .into_iter()
                            .map(|value| super::metric::TagValue::from(value.value))
                            .collect(),
                    )
                })
                .collect(),
        );
        // The current Vector encoding includes copies of the "single" values of tags in `tags_v2`
        // above. Only re-add a v1 value when it disagrees with v2; inserting an already-selected
        // value would reorder an otherwise canonical enhanced tag set.
        for (tag, value) in metric.tags_v1 {
            if tags.get(&tag) != Some(value.as_str()) {
                tags.insert(tag, value);
            }
        }
        let tags = (!tags.is_empty()).then_some(tags);

        let value = require_variant(metric.value)?.try_into()?;

        let metadata = decode_event_metadata(metric.metadata_full, metric.metadata)?;

        Ok(Self::new_with_metadata(name, kind, value, metadata)
            .with_namespace(namespace)
            .with_tags(tags)
            .with_timestamp(timestamp)
            .with_interval_ms(std::num::NonZeroU32::new(metric.interval_ms)))
    }
}

impl TryFrom<EventWrapper> for super::Event {
    type Error = DecodeError;

    fn try_from(proto: EventWrapper) -> Result<Self, Self::Error> {
        match require_variant(proto.event)? {
            Event::Log(proto) => Ok(Self::Log(proto.try_into()?)),
            Event::Metric(proto) => Ok(Self::Metric(proto.try_into()?)),
            Event::Trace(proto) => Ok(Self::Trace(proto.try_into()?)),
        }
    }
}

impl From<super::LogEvent> for Log {
    fn from(log_event: super::LogEvent) -> Self {
        WithMetadata::<Self>::from(log_event).data
    }
}

impl From<super::TraceEvent> for Trace {
    fn from(trace: super::TraceEvent) -> Self {
        WithMetadata::<Self>::from(trace).data
    }
}

impl From<super::LogEvent> for WithMetadata<Log> {
    fn from(log_event: super::LogEvent) -> Self {
        let (value, metadata) = log_event.into_parts();

        // Due to the backwards compatibility requirement by the
        // "event_can_go_from_raw_prost_to_eventarray_encodable" test, "fields" must not
        // be empty, since that will decode as an empty array. A "dummy" value is placed
        // in fields instead which is ignored during decoding. To reduce encoding bloat
        // from a dummy value, it is only used when the root value type is not an object.
        // Once this backwards compatibility is no longer required, "fields" can
        // be entirely removed from the Log object.
        let (fields, value) = if let VrlValue::Object(fields) = value {
            // Use only "fields" to prevent having to use the dummy value.
            let fields = fields
                .into_iter()
                .map(|(k, v)| (k.into(), encode_value(v)))
                .collect::<BTreeMap<_, _>>();

            (fields, None)
        } else {
            // Must insert at least one field, otherwise the field is omitted entirely on the
            // Protocol Buffers side. The dummy field value is ultimately ignored in the decoding
            // step since `value` is provided.
            let mut dummy_fields = BTreeMap::new();
            dummy_fields.insert(".".to_owned(), encode_value(VrlValue::Null));

            (dummy_fields, Some(encode_value(value)))
        };

        #[allow(deprecated)]
        let data = Log {
            fields,
            value,
            metadata: Some(encode_value(metadata.value().clone())),
            metadata_full: Some(metadata.clone().into()),
        };

        Self { data, metadata }
    }
}

impl From<super::TraceEvent> for WithMetadata<Trace> {
    fn from(trace: super::TraceEvent) -> Self {
        let (fields, metadata) = trace.into_parts();
        let fields = fields
            .into_iter()
            .map(|(k, v)| (k.into(), encode_value(v)))
            .collect::<BTreeMap<_, _>>();

        #[allow(deprecated)]
        let data = Trace {
            fields,
            metadata: Some(encode_value(metadata.value().clone())),
            metadata_full: Some(metadata.clone().into()),
        };

        Self { data, metadata }
    }
}

impl From<super::Metric> for Metric {
    fn from(metric: super::Metric) -> Self {
        WithMetadata::<Self>::from(metric).data
    }
}

impl From<super::MetricValue> for MetricValue {
    fn from(value: super::MetricValue) -> Self {
        match value {
            super::MetricValue::Counter { value } => Self::Counter(Counter { value }),
            super::MetricValue::Gauge { value } => Self::Gauge(Gauge { value }),
            super::MetricValue::Set { values } => Self::Set(Set {
                values: values.into_iter().collect(),
            }),
            super::MetricValue::Distribution { samples, statistic } => {
                Self::Distribution2(Distribution2 {
                    samples: samples.into_iter().map(Into::into).collect(),
                    statistic: match statistic {
                        super::StatisticKind::Histogram => StatisticKind::Histogram,
                        super::StatisticKind::Summary => StatisticKind::Summary,
                    }
                    .into(),
                })
            }
            super::MetricValue::AggregatedHistogram {
                buckets,
                count,
                sum,
            } => Self::AggregatedHistogram3(AggregatedHistogram3 {
                buckets: buckets.into_iter().map(Into::into).collect(),
                count,
                // Readers that predate `sum_missing` ignore it and see zero.
                sum: sum.unwrap_or(0.0),
                sum_missing: sum.is_none(),
            }),
            super::MetricValue::AggregatedSummary {
                quantiles,
                count,
                sum,
            } => Self::AggregatedSummary3(AggregatedSummary3 {
                quantiles: quantiles.into_iter().map(Into::into).collect(),
                count,
                sum,
            }),
            super::MetricValue::Sketch { sketch } => match sketch {
                MetricSketch::AgentDDSketch(ddsketch) => {
                    let bin_map = ddsketch.bin_map();
                    let (keys, counts) = bin_map.into_parts();
                    let keys = keys.into_iter().map(i32::from).collect();
                    let counts = counts.into_iter().map(u32::from).collect();

                    Self::Sketch(Sketch {
                        sketch: Some(sketch::Sketch::AgentDdSketch(sketch::AgentDdSketch {
                            count: ddsketch.count(),
                            min: ddsketch.min().unwrap_or(f64::MAX),
                            max: ddsketch.max().unwrap_or(f64::MIN),
                            sum: ddsketch.sum().unwrap_or(0.0),
                            avg: ddsketch.avg().unwrap_or(0.0),
                            k: keys,
                            n: counts,
                        })),
                    })
                }
            },
            super::MetricValue::NativeHistogram(histogram) => {
                Self::NativeHistogram(Box::new((*histogram).into()))
            }
        }
    }
}

impl From<super::Metric> for WithMetadata<Metric> {
    fn from(metric: super::Metric) -> Self {
        let (series, data, metadata) = metric.into_parts();
        let data = Metric::from_event_parts::<true>(series, data, metadata.clone());
        Self { data, metadata }
    }
}

impl Metric {
    fn from_event_parts<const INCLUDE_DEPRECATED_FIELDS: bool>(
        series: super::metric::MetricSeries,
        data: super::metric::MetricData,
        metadata: EventMetadata,
    ) -> Self {
        let name = series.name.name;
        let namespace = series.name.namespace.unwrap_or_default();

        let timestamp = data.time.timestamp.map(|ts| prost_types::Timestamp {
            seconds: ts.timestamp(),
            nanos: i32::try_from(ts.timestamp_subsec_nanos())
                .expect("chrono subsecond nanoseconds fit in i32"),
        });

        let interval_ms = data.time.interval_ms.map_or(0, std::num::NonZeroU32::get);

        let tags = series.tags.unwrap_or_default();

        let kind = match data.kind {
            super::MetricKind::Incremental => metric::Kind::Incremental,
            super::MetricKind::Absolute => metric::Kind::Absolute,
        }
        .into();

        let metric = MetricValue::from(data.value);

        // Include the "single" value of the tags in order to be forward-compatible with older
        // versions of Vector.
        let tags_v1 = if INCLUDE_DEPRECATED_FIELDS {
            tags.0
                .iter()
                .filter_map(|(tag, values)| {
                    values
                        .as_single()
                        .map(|value| (tag.clone(), value.to_string()))
                })
                .collect()
        } else {
            BTreeMap::new()
        };
        // These are the full tag values.
        let tags_v2 = tags
            .0
            .into_iter()
            .map(|(tag, values)| {
                let values = values
                    .into_iter()
                    .map(|value| TagValue {
                        value: value.into_option(),
                    })
                    .collect();
                (tag, TagValues { values })
            })
            .collect();

        #[allow(deprecated)]
        Self {
            name,
            namespace,
            namespace_v2: None,
            timestamp,
            tags_v1,
            tags_v2,
            kind,
            interval_ms,
            value: Some(metric),
            metadata: INCLUDE_DEPRECATED_FIELDS.then(|| encode_value(metadata.value().clone())),
            metadata_full: Some(metadata.into()),
        }
    }
}

impl From<super::Event> for Event {
    fn from(event: super::Event) -> Self {
        WithMetadata::<Self>::from(event).data
    }
}

impl From<super::Event> for WithMetadata<Event> {
    fn from(event: super::Event) -> Self {
        match event {
            super::Event::Log(log_event) => WithMetadata::<Log>::from(log_event).into(),
            super::Event::Metric(metric) => WithMetadata::<Metric>::from(metric).into(),
            super::Event::Trace(trace) => WithMetadata::<Trace>::from(trace).into(),
        }
    }
}

impl From<super::Event> for EventWrapper {
    fn from(event: super::Event) -> Self {
        WithMetadata::<EventWrapper>::from(event).data
    }
}

impl From<super::Event> for WithMetadata<EventWrapper> {
    fn from(event: super::Event) -> Self {
        WithMetadata::<Event>::from(event).into()
    }
}

impl EventWrapper {
    /// Converts an event without constructing deprecated Protobuf fields.
    ///
    /// Binary native encoding continues to use the standard `From` conversion so older
    /// receivers and its wider object-root nesting boundary remain compatible. Native JSON uses
    /// this conversion because deprecated fields are omitted from its published representation.
    pub fn from_event_for_native_json(event: super::Event) -> Self {
        let event = match event {
            super::Event::Log(log) => {
                let (value, metadata) = log.into_parts();
                #[allow(deprecated)]
                let log = Log {
                    fields: BTreeMap::new(),
                    value: Some(encode_value(value)),
                    metadata: None,
                    metadata_full: Some(metadata.into()),
                };
                Event::Log(log)
            }
            super::Event::Metric(metric) => {
                let has_namespace = metric.namespace().is_some();
                let (series, data, metadata) = metric.into_parts();
                let mut metric = Metric::from_event_parts::<false>(series, data, metadata);
                if has_namespace {
                    metric.namespace_v2 = Some(std::mem::take(&mut metric.namespace));
                }
                Event::Metric(metric)
            }
            super::Event::Trace(trace) => {
                let (fields, metadata) = trace.into_parts();
                #[allow(deprecated)]
                let trace = Trace {
                    fields: encode_map(fields).fields,
                    metadata: None,
                    metadata_full: Some(metadata.into()),
                };
                Event::Trace(trace)
            }
        };

        Self { event: Some(event) }
    }
}

impl From<AgentDDSketch> for Sketch {
    fn from(ddsketch: AgentDDSketch) -> Self {
        let bin_map = ddsketch.bin_map();
        let (keys, counts) = bin_map.into_parts();
        let ddsketch = sketch::AgentDdSketch {
            count: ddsketch.count(),
            min: ddsketch.min().unwrap_or(f64::MAX),
            max: ddsketch.max().unwrap_or(f64::MIN),
            sum: ddsketch.sum().unwrap_or(0.0),
            avg: ddsketch.avg().unwrap_or(0.0),
            k: keys.into_iter().map(i32::from).collect(),
            n: counts.into_iter().map(u32::from).collect(),
        };
        Sketch {
            sketch: Some(sketch::Sketch::AgentDdSketch(ddsketch)),
        }
    }
}

impl TryFrom<sketch::AgentDdSketch> for MetricSketch {
    type Error = DecodeError;

    fn try_from(sketch: sketch::AgentDdSketch) -> Result<Self, Self::Error> {
        // These safe conversions are annoying because the Datadog Agent internally uses i16/u16,
        // but the proto definition uses i32/u32, so we have to jump through these hoops.
        let keys = sketch
            .k
            .into_iter()
            .map(|k| (k, k > 0))
            .map(|(k, pos)| {
                k.try_into()
                    .unwrap_or(if pos { i16::MAX } else { i16::MIN })
            })
            .collect::<Vec<_>>();
        let counts = sketch
            .n
            .into_iter()
            .map(|n| n.try_into().unwrap_or(u16::MAX))
            .collect::<Vec<_>>();
        Ok(MetricSketch::AgentDDSketch(
            AgentDDSketch::from_raw(
                sketch.count,
                sketch.min,
                sketch.max,
                sketch.sum,
                sketch.avg,
                &keys,
                &counts,
            )
            .ok_or(DecodeError::MismatchedSketchBins)?,
        ))
    }
}

impl From<super::metadata::Secrets> for Secrets {
    fn from(value: super::metadata::Secrets) -> Self {
        Self {
            entries: value.into_iter().map(|(k, v)| (k, v.to_string())).collect(),
        }
    }
}

impl From<Secrets> for super::metadata::Secrets {
    fn from(value: Secrets) -> Self {
        let mut secrets = Self::new();
        for (k, v) in value.entries {
            secrets.insert(k, v);
        }

        secrets
    }
}

impl From<super::DatadogMetricOriginMetadata> for DatadogOriginMetadata {
    fn from(value: super::DatadogMetricOriginMetadata) -> Self {
        Self {
            metric_type: value.metric_type(),
            origin_product: value.product(),
            origin_category: value.category(),
            origin_service: value.service(),
        }
    }
}

impl From<DatadogOriginMetadata> for super::DatadogMetricOriginMetadata {
    fn from(value: DatadogOriginMetadata) -> Self {
        Self::new(
            value.origin_product,
            value.origin_category,
            value.origin_service,
        )
        .with_metric_type(value.metric_type)
    }
}

impl From<crate::config::OutputId> for OutputId {
    fn from(value: crate::config::OutputId) -> Self {
        Self {
            component: value.component.into_id(),
            port: value.port,
        }
    }
}

impl From<OutputId> for crate::config::OutputId {
    fn from(value: OutputId) -> Self {
        Self::from((value.component, value.port))
    }
}

impl From<EventMetadata> for Metadata {
    fn from(value: EventMetadata) -> Self {
        let super::metadata::Inner {
            value,
            secrets,
            source_id,
            source_type,
            upstream_id,
            datadog_origin_metadata,
            datadog_metric_unit,
            source_event_id,
            trace_layout,
            ..
        } = value.into_owned();

        let secrets = (!secrets.is_empty()).then(|| secrets.into());

        Self {
            value: Some(encode_value(value)),
            datadog_origin_metadata: datadog_origin_metadata.map(Into::into),
            source_id: source_id.map(|s| s.to_string()),
            source_type: source_type.map(|s| s.to_string()),
            upstream_id: upstream_id.map(|id| id.as_ref().clone()).map(Into::into),
            secrets,
            source_event_id: source_event_id.map_or(vec![], std::convert::Into::into),
            datadog_metric_unit: datadog_metric_unit.map(|unit| unit.to_string()),
            trace_layout: encode_trace_layout(trace_layout),
        }
    }
}

impl TryFrom<Metadata> for EventMetadata {
    type Error = DecodeError;

    fn try_from(value: Metadata) -> Result<Self, Self::Error> {
        let Metadata {
            value: metadata_value,
            source_id,
            source_type,
            upstream_id,
            secrets,
            datadog_origin_metadata,
            datadog_metric_unit,
            source_event_id,
            trace_layout,
        } = value;

        let metadata_value = match metadata_value {
            Some(value) => decode_value(value)?,
            None => None,
        };
        let source_id = source_id.map(|s| Arc::new(s.into()));
        let upstream_id = upstream_id.map(|id| Arc::new(id.into()));
        let secrets = secrets.map(Into::into);
        let datadog_origin_metadata = datadog_origin_metadata.map(Into::into);
        let source_event_id = if source_event_id.is_empty() {
            None
        } else {
            match Uuid::from_slice(&source_event_id) {
                Ok(id) => Some(id),
                Err(error) => {
                    error!(
                        %error,
                        source_event_id = %String::from_utf8_lossy(&source_event_id),
                        "Failed to parse source_event_id.",
                    );
                    None
                }
            }
        };

        Ok(EventMetadata {
            inner: Arc::new(Inner {
                value: metadata_value
                    .unwrap_or_else(|| vrl::value::Value::Object(ObjectMap::new())),
                secrets: secrets.unwrap_or_default(),
                finalizers: EventFinalizers::default(),
                source_id,
                source_type: source_type.map(Into::into),
                upstream_id,
                schema_definition: None,
                dropped_fields: ObjectMap::new(),
                datadog_origin_metadata,
                datadog_metric_unit: datadog_metric_unit.map(Arc::from),
                trace_layout: decode_trace_layout(trace_layout),
                source_event_id,
            }),
            last_transform_timestamp: None,
        })
    }
}

fn encode_trace_layout(layout: Option<super::TraceLayout>) -> Option<i32> {
    Some(match layout? {
        super::TraceLayout::Datadog => TraceLayout::Datadog as i32,
        super::TraceLayout::OtelFlattened => TraceLayout::OtelFlattened as i32,
        super::TraceLayout::OtlpResourceSpans => TraceLayout::OtlpResourceSpans as i32,
        super::TraceLayout::Unrecognized(value) => value,
    })
}

fn decode_trace_layout(value: Option<i32>) -> Option<super::TraceLayout> {
    let value = value?;
    Some(match TraceLayout::try_from(value) {
        Ok(TraceLayout::Datadog) => super::TraceLayout::Datadog,
        Ok(TraceLayout::OtelFlattened) => super::TraceLayout::OtelFlattened,
        Ok(TraceLayout::OtlpResourceSpans) => super::TraceLayout::OtlpResourceSpans,
        Ok(TraceLayout::Unspecified) | Err(_) => super::TraceLayout::Unrecognized(value),
    })
}

fn decode_event_metadata(
    metadata_full: Option<Metadata>,
    metadata: Option<Value>,
) -> Result<EventMetadata, DecodeError> {
    if let Some(full) = metadata_full {
        full.try_into()
    } else if let Some(value) = metadata {
        Ok(decode_value(value)?
            .map_or_else(EventMetadata::default, EventMetadata::default_with_value))
    } else {
        Ok(EventMetadata::default())
    }
}

fn decode_timestamp(
    ts: &prost_types::Timestamp,
) -> Result<chrono::DateTime<chrono::Utc>, DecodeError> {
    let nanos = u32::try_from(ts.nanos).map_err(|_| DecodeError::InvalidTimestamp)?;
    chrono::Utc
        .timestamp_opt(ts.seconds, nanos)
        .single()
        .ok_or(DecodeError::InvalidTimestamp)
}

fn decode_value(input: Value) -> Result<Option<super::Value>, DecodeError> {
    match input.kind {
        Some(value::Kind::RawBytes(data)) => Ok(Some(super::Value::Bytes(data))),
        Some(value::Kind::Timestamp(ts)) => {
            Ok(Some(super::Value::Timestamp(decode_timestamp(&ts)?)))
        }
        Some(value::Kind::Integer(value)) => Ok(Some(super::Value::Integer(value))),
        Some(value::Kind::Float(value)) => {
            let value = NotNan::new(value).map_err(|_| DecodeError::NanFloat)?;
            Ok(Some(super::Value::Float(value)))
        }
        Some(value::Kind::Boolean(value)) => Ok(Some(super::Value::Boolean(value))),
        Some(value::Kind::Map(map)) => decode_map(map.fields),
        Some(value::Kind::Array(array)) => decode_array(array.items),
        Some(value::Kind::Null(_)) => Ok(Some(super::Value::Null)),
        None => {
            error!("Encoded event contains unknown value kind.");
            Ok(None)
        }
    }
}

fn decode_map(fields: BTreeMap<String, Value>) -> Result<Option<super::Value>, DecodeError> {
    let mut map = ObjectMap::new();
    for (key, value) in fields {
        let Some(decoded) = decode_value(value)? else {
            return Ok(None);
        };
        map.insert(key.into(), decoded);
    }
    Ok(Some(event::Value::Object(map)))
}

fn decode_array(items: Vec<Value>) -> Result<Option<super::Value>, DecodeError> {
    let mut decoded_items = Vec::with_capacity(items.len());
    for item in items {
        let Some(decoded) = decode_value(item)? else {
            return Ok(None);
        };
        decoded_items.push(decoded);
    }
    Ok(Some(super::Value::Array(decoded_items)))
}

fn encode_value(value: super::Value) -> Value {
    Value {
        kind: match value {
            super::Value::Bytes(b) => Some(value::Kind::RawBytes(b)),
            super::Value::String(s) => Some(value::Kind::RawBytes(s.into_bytes())),
            super::Value::Regex(regex) => Some(value::Kind::RawBytes(regex.as_bytes())),
            super::Value::Timestamp(ts) => Some(value::Kind::Timestamp(prost_types::Timestamp {
                seconds: ts.timestamp(),
                nanos: i32::try_from(ts.timestamp_subsec_nanos())
                    .expect("chrono subsecond nanoseconds fit in i32"),
            })),
            super::Value::Integer(value) => Some(value::Kind::Integer(value)),
            super::Value::Float(value) => Some(value::Kind::Float(value.into_inner())),
            super::Value::Boolean(value) => Some(value::Kind::Boolean(value)),
            super::Value::Object(fields) => Some(value::Kind::Map(encode_map(fields))),
            super::Value::Array(items) => Some(value::Kind::Array(encode_array(items))),
            super::Value::Null => Some(value::Kind::Null(ValueNull::NullValue as i32)),
        },
    }
}

fn encode_map(fields: ObjectMap) -> ValueMap {
    ValueMap {
        fields: fields
            .into_iter()
            .map(|(key, value)| (key.into(), encode_value(value)))
            .collect(),
    }
}

fn encode_array(items: Vec<super::Value>) -> ValueArray {
    ValueArray {
        items: items.into_iter().map(encode_value).collect(),
    }
}

#[cfg(test)]
mod tests {
    use prost::Message as _;

    use super::*;
    use crate::event::{MetricValue as EventMetricValue, metric};

    // These payloads are frozen to pin legacy protobuf field numbers on the wire. Do not
    // regenerate them from the current Rust types; each payload's exact contents are documented
    // below and mirrored by its test assertions.

    // Pre-v23 Log with deprecated fields map entry message="hello" and no value field. This pins
    // decoding for logs produced before object-root logs moved to the Value representation.
    const PRE_V23_LOG_FIELDS: &[u8] = &[
        10, 18, 10, 7, 109, 101, 115, 115, 97, 103, 101, 18, 7, 10, 5, 104, 101, 108, 108, 111,
    ];

    // EventArray.metrics containing four pre-v24 metrics:
    // - AggregatedHistogram1 (field 9): bucket 1.5/count 2, total count 2, sum 3.0.
    // - AggregatedHistogram2 (field 13): bucket 1.5/count 2, total count 2, sum 3.0.
    // - AggregatedSummary1 (field 10): quantile 0.5/value 1.5, count 2, sum 3.0.
    // - AggregatedSummary2 (field 14): quantile 0.5/value 1.5, count 2, sum 3.0.
    // These variants use the legacy u32 count representation.
    const PRE_V24_METRICS: &[u8] = &[
        18, 170, 1, 10, 38, 10, 10, 104, 105, 115, 116, 111, 103, 114, 97, 109, 49, 74, 24, 10, 8,
        0, 0, 0, 0, 0, 0, 248, 63, 18, 1, 2, 24, 2, 33, 0, 0, 0, 0, 0, 0, 8, 64, 10, 38, 10, 10,
        104, 105, 115, 116, 111, 103, 114, 97, 109, 50, 106, 24, 10, 11, 9, 0, 0, 0, 0, 0, 0, 248,
        63, 16, 2, 16, 2, 25, 0, 0, 0, 0, 0, 0, 8, 64, 10, 43, 10, 8, 115, 117, 109, 109, 97, 114,
        121, 49, 82, 31, 10, 8, 0, 0, 0, 0, 0, 0, 224, 63, 18, 8, 0, 0, 0, 0, 0, 0, 248, 63, 24, 2,
        33, 0, 0, 0, 0, 0, 0, 8, 64, 10, 43, 10, 8, 115, 117, 109, 109, 97, 114, 121, 50, 114, 31,
        10, 18, 9, 0, 0, 0, 0, 0, 0, 224, 63, 17, 0, 0, 0, 0, 0, 0, 248, 63, 16, 2, 25, 0, 0, 0, 0,
        0, 0, 8, 64,
    ];

    // Pre-v27 Metric named "requests" with tags_v1 field 3 set to service="api" and a
    // Counter value of 1.0. This pins the legacy single-valued metric-tag representation.
    const PRE_V27_TAGS: &[u8] = &[
        10, 8, 114, 101, 113, 117, 101, 115, 116, 115, 26, 14, 10, 7, 115, 101, 114, 118, 105, 99,
        101, 18, 3, 97, 112, 105, 42, 9, 9, 0, 0, 0, 0, 0, 0, 240, 63,
    ];

    // Pre-v34 Log with deprecated metadata field 3 containing the bytes "legacy metadata".
    const PRE_V34_LOG_METADATA: &[u8] = &[
        26, 17, 10, 15, 108, 101, 103, 97, 99, 121, 32, 109, 101, 116, 97, 100, 97, 116, 97,
    ];

    // Pre-v34 Trace with deprecated metadata field 2 containing the bytes "legacy metadata".
    const PRE_V34_TRACE_METADATA: &[u8] = &[
        18, 17, 10, 15, 108, 101, 103, 97, 99, 121, 32, 109, 101, 116, 97, 100, 97, 116, 97,
    ];

    // Pre-v34 Metric named "requests" with a Counter value of 1.0 and deprecated metadata
    // field 19 containing the bytes "legacy metadata".
    const PRE_V34_METRIC_METADATA: &[u8] = &[
        10, 8, 114, 101, 113, 117, 101, 115, 116, 115, 42, 9, 9, 0, 0, 0, 0, 0, 0, 240, 63, 154, 1,
        17, 10, 15, 108, 101, 103, 97, 99, 121, 32, 109, 101, 116, 97, 100, 97, 116, 97,
    ];

    // Pre-v41 Metadata with source_type field 4 set to "legacy" and no source_event_id field 7.
    // This pins the expected default when decoding payloads created before event IDs existed.
    const PRE_V41_METADATA: &[u8] = &[34, 6, 108, 101, 103, 97, 99, 121];

    // Current EventWrapper.metric containing:
    // - name field 1 set to "requests", kind field 4 set to Absolute, and Counter field 5 set to 1.0;
    // - namespace field 11 set to "production", with namespace_v2 field 22 absent;
    // - the empty legacy metadata field 19 and current metadata_full field 21.
    // This pins binary native to the legacy namespace field while native JSON uses the
    // presence-aware field.
    const CURRENT_NATIVE_NAMESPACE: &[u8] = &[
        18, 47, 10, 8, 114, 101, 113, 117, 101, 115, 116, 115, 32, 1, 42, 9, 9, 0, 0, 0, 0, 0, 0,
        240, 63, 90, 10, 112, 114, 111, 100, 117, 99, 116, 105, 111, 110, 154, 1, 2, 58, 0, 170, 1,
        4, 10, 2, 58, 0,
    ];

    #[test]
    fn decodes_pre_v23_log_fields() {
        let decoded = crate::event::LogEvent::try_from(Log::decode(PRE_V23_LOG_FIELDS).unwrap())
            .expect("legacy log fields should decode");

        assert_eq!(
            decoded.value(),
            &VrlValue::Object(vrl::objectmap! {
                "message" => VrlValue::from("hello")
            })
        );
    }

    #[test]
    fn decodes_pre_v24_histogram_and_summary_variants() {
        let expected = [
            EventMetricValue::AggregatedHistogram {
                buckets: vec![metric::Bucket {
                    upper_limit: 1.5,
                    count: 2,
                }],
                count: 2,
                sum: Some(3.0),
            },
            EventMetricValue::AggregatedHistogram {
                buckets: vec![metric::Bucket {
                    upper_limit: 1.5,
                    count: 2,
                }],
                count: 2,
                sum: Some(3.0),
            },
            EventMetricValue::AggregatedSummary {
                quantiles: vec![metric::Quantile {
                    quantile: 0.5,
                    value: 1.5,
                }],
                count: 2,
                sum: 3.0,
            },
            EventMetricValue::AggregatedSummary {
                quantiles: vec![metric::Quantile {
                    quantile: 0.5,
                    value: 1.5,
                }],
                count: 2,
                sum: 3.0,
            },
        ];

        let encoded = EventArray::decode(PRE_V24_METRICS).unwrap();
        let Some(event_array::Events::Metrics(metrics)) = encoded.events else {
            panic!("legacy payload did not contain metrics");
        };
        let decoded = metrics
            .metrics
            .into_iter()
            .map(|metric| {
                crate::event::Metric::try_from(metric).expect("legacy metric should decode")
            })
            .map(|metric| metric.value().clone())
            .collect::<Vec<_>>();

        assert_eq!(decoded, expected);
    }

    /// A histogram marked `sum_missing` reported no sum, whatever `sum` carries.
    #[test]
    fn decodes_histogram_marked_sum_missing_as_absent() {
        let value = MetricValue::AggregatedHistogram3(AggregatedHistogram3 {
            buckets: vec![HistogramBucket3 {
                upper_limit: 1.5,
                count: 2,
            }],
            count: 2,
            sum: 7.0,
            sum_missing: true,
        });

        assert_eq!(
            EventMetricValue::try_from(value).expect("marked histogram should decode"),
            EventMetricValue::AggregatedHistogram {
                buckets: vec![metric::Bucket {
                    upper_limit: 1.5,
                    count: 2,
                }],
                count: 2,
                sum: None,
            }
        );
    }

    fn encode_histogram(sum: Option<f64>) -> AggregatedHistogram3 {
        let value = MetricValue::from(EventMetricValue::AggregatedHistogram {
            buckets: vec![metric::Bucket {
                upper_limit: 1.5,
                count: 2,
            }],
            count: 2,
            sum,
        });

        let MetricValue::AggregatedHistogram3(hist) = value else {
            panic!("expected AggregatedHistogram3, got {value:?}");
        };
        hist
    }

    /// A reported sum of zero must not be mistaken for a missing one.
    #[test]
    fn encodes_reported_zero_sum_without_marker() {
        let hist = encode_histogram(Some(0.0));
        assert!(!hist.sum_missing);
        assert_eq!(hist.sum, 0.0);
    }

    /// Readers that predate `sum_missing` skip it, so the zero in `sum` is what they see.
    #[test]
    fn encodes_unreported_sum_as_marked_zero() {
        let hist = encode_histogram(None);
        assert!(hist.sum_missing);
        assert_eq!(hist.sum, 0.0);
    }

    #[test]
    fn decodes_pre_v27_single_valued_metric_tags() {
        let encoded = Metric::decode(PRE_V27_TAGS).unwrap();

        let decoded =
            crate::event::Metric::try_from(encoded).expect("legacy metric tags should decode");

        assert_eq!(decoded.tag_value("service").as_deref(), Some("api"));
    }

    #[test]
    fn current_metric_tags_preserve_enhanced_value_order() {
        let mut tags = metric::MetricTags::default();
        tags.set_multi_value(
            "service".to_owned(),
            [
                metric::TagValue::Value(String::new()),
                metric::TagValue::Bare,
            ],
        );
        let event = crate::event::Metric::new(
            "requests",
            crate::event::MetricKind::Absolute,
            EventMetricValue::Counter { value: 1.0 },
        )
        .with_tags(Some(tags));

        let decoded = crate::event::Metric::try_from(Metric::from(event))
            .expect("encoded metric should decode");
        let values = decoded
            .tags()
            .unwrap()
            .iter_all()
            .map(|(_, value)| value.map(str::to_owned))
            .collect::<Vec<_>>();

        assert_eq!(values, [Some(String::new()), None]);
    }

    #[test]
    #[allow(deprecated)]
    fn native_json_log_encoding_does_not_change_native_protobuf_encoding() {
        let mut event = crate::event::Event::Log(crate::event::LogEvent::from(vrl::objectmap! {
            "message" => VrlValue::from("hello")
        }));
        *event.metadata_mut().value_mut() = VrlValue::from("transport metadata");

        let native = EventWrapper::from(event.clone()).event.unwrap();
        let native_json = EventWrapper::from_event_for_native_json(event)
            .event
            .unwrap();
        let (Event::Log(native), Event::Log(native_json)) = (native, native_json) else {
            panic!("event wrappers did not contain logs");
        };

        assert!(!native.fields.is_empty());
        assert!(native.value.is_none());
        assert!(native_json.fields.is_empty());
        assert!(native_json.value.is_some());
        assert!(native.metadata.is_some());
        assert!(native_json.metadata.is_none());
        assert_eq!(native.metadata_full, native_json.metadata_full);
    }

    #[test]
    #[allow(deprecated)]
    fn native_json_metric_encoding_preserves_namespace_presence() {
        for namespace in [None, Some(""), Some("production")] {
            let event = crate::event::Event::Metric(
                crate::event::Metric::new(
                    "requests",
                    crate::event::MetricKind::Absolute,
                    EventMetricValue::Counter { value: 1.0 },
                )
                .with_namespace(namespace.map(str::to_owned))
                .with_tags(Some(crate::metric_tags!("service" => "api"))),
            );

            let native = EventWrapper::from(event.clone()).event.unwrap();
            let native_json = EventWrapper::from_event_for_native_json(event)
                .event
                .unwrap();
            let (Event::Metric(native), Event::Metric(native_json)) = (native, native_json) else {
                panic!("event wrappers did not contain metrics");
            };

            assert_eq!(native.namespace, namespace.unwrap_or_default());
            assert_eq!(native.namespace_v2, None);
            assert_eq!(native_json.namespace, "");
            assert_eq!(native_json.namespace_v2.as_deref(), namespace);
            assert_eq!(
                native.tags_v1.get("service").map(String::as_str),
                Some("api")
            );
            assert!(native_json.tags_v1.is_empty());
            assert_eq!(native.tags_v2, native_json.tags_v2);
            assert!(native.metadata.is_some());
            assert!(native_json.metadata.is_none());
            assert_eq!(native.metadata_full, native_json.metadata_full);
            assert_eq!(
                crate::event::Metric::try_from(native_json)
                    .expect("native JSON metric should decode")
                    .namespace(),
                namespace
            );
        }
    }

    #[test]
    #[allow(deprecated)]
    fn native_json_trace_encoding_omits_legacy_metadata() {
        let event = crate::event::Event::Trace(crate::event::TraceEvent::from_parts(
            vrl::objectmap! { "message" => VrlValue::from("hello") },
            EventMetadata::default_with_value(VrlValue::from("transport metadata")),
        ));

        let native = EventWrapper::from(event.clone()).event.unwrap();
        let native_json = EventWrapper::from_event_for_native_json(event)
            .event
            .unwrap();
        let (Event::Trace(native), Event::Trace(native_json)) = (native, native_json) else {
            panic!("event wrappers did not contain traces");
        };

        assert_eq!(native.fields, native_json.fields);
        assert!(native.metadata.is_some());
        assert!(native_json.metadata.is_none());
        assert_eq!(native.metadata_full, native_json.metadata_full);
    }

    #[test]
    fn namespace_v2_takes_precedence_over_legacy_namespace() {
        let metric = Metric {
            name: "requests".to_owned(),
            namespace: "legacy".to_owned(),
            namespace_v2: Some("current".to_owned()),
            value: Some(MetricValue::Counter(Counter { value: 1.0 })),
            ..Default::default()
        };

        assert_eq!(
            crate::event::Metric::try_from(metric)
                .expect("metric with namespace_v2 should decode")
                .namespace(),
            Some("current")
        );
    }

    #[test]
    fn binary_native_keeps_namespace_on_field_11() {
        let event = crate::event::Event::Metric(
            crate::event::Metric::new_with_metadata(
                "requests",
                crate::event::MetricKind::Absolute,
                EventMetricValue::Counter { value: 1.0 },
                crate::event::EventMetadata::default().with_source_event_id(None),
            )
            .with_namespace(Some("production".to_owned())),
        );

        assert_eq!(
            EventWrapper::from(event).encode_to_vec(),
            CURRENT_NATIVE_NAMESPACE
        );
    }

    #[test]
    #[allow(deprecated)]
    fn decodes_pre_v34_metadata_for_all_event_types() {
        let expected = VrlValue::from("legacy metadata");

        let log = crate::event::LogEvent::try_from(Log::decode(PRE_V34_LOG_METADATA).unwrap())
            .expect("legacy log metadata should decode");
        let trace =
            crate::event::TraceEvent::try_from(Trace::decode(PRE_V34_TRACE_METADATA).unwrap())
                .expect("legacy trace metadata should decode");
        let metric =
            crate::event::Metric::try_from(Metric::decode(PRE_V34_METRIC_METADATA).unwrap())
                .expect("legacy metric metadata should decode");

        assert_eq!(log.metadata().value(), &expected);
        assert_eq!(trace.metadata().value(), &expected);
        assert_eq!(metric.metadata().value(), &expected);
    }

    #[test]
    fn decodes_pre_v41_metadata_without_source_event_id() {
        let decoded = EventMetadata::try_from(Metadata::decode(PRE_V41_METADATA).unwrap())
            .expect("legacy metadata should decode");

        assert_eq!(decoded.source_event_id(), None);
        assert_eq!(decoded.source_type(), Some("legacy"));
        assert_eq!(decoded.trace_layout(), None);
    }

    #[test]
    fn missing_event_array_variant_is_an_error() {
        let proto = EventArray { events: None };
        assert_eq!(
            array::EventArray::try_from(proto),
            Err(DecodeError::UnrecognizedEventVariant)
        );
    }

    #[test]
    fn missing_event_wrapper_variant_is_an_error() {
        let proto = EventWrapper { event: None };
        assert_eq!(
            crate::event::Event::try_from(proto),
            Err(DecodeError::UnrecognizedEventVariant)
        );
    }

    #[test]
    fn missing_metric_value_variant_is_an_error() {
        let proto = Metric {
            name: "requests".into(),
            value: None,
            ..Metric::default()
        };
        assert_eq!(
            crate::event::Metric::try_from(proto),
            Err(DecodeError::UnrecognizedEventVariant)
        );
    }

    #[test]
    fn missing_sketch_variant_is_an_error() {
        let proto = Metric {
            name: "requests".into(),
            value: Some(MetricValue::Sketch(Sketch { sketch: None })),
            ..Metric::default()
        };
        assert_eq!(
            crate::event::Metric::try_from(proto),
            Err(DecodeError::UnrecognizedEventVariant)
        );
    }

    #[test]
    fn mismatched_sketch_bins_is_an_error() {
        let proto = Metric {
            name: "requests".into(),
            value: Some(MetricValue::Sketch(Sketch {
                sketch: Some(sketch::Sketch::AgentDdSketch(sketch::AgentDdSketch {
                    count: 1,
                    min: 0.0,
                    max: 1.0,
                    sum: 1.0,
                    avg: 1.0,
                    k: vec![1],
                    n: vec![1, 2],
                })),
            })),
            ..Metric::default()
        };
        assert_eq!(
            crate::event::Metric::try_from(proto),
            Err(DecodeError::MismatchedSketchBins)
        );
    }

    #[test]
    fn strings_preserve_bytes_wire_encoding() {
        let string = VrlValue::from("café\n");
        let bytes = VrlValue::Bytes("café\n".into());
        let encoded = encode_value(string.clone());
        assert_eq!(encoded.encode_to_vec(), encode_value(bytes).encode_to_vec());
        let decoded = decode_value(encoded).unwrap().unwrap();
        assert!(matches!(decoded, VrlValue::Bytes(_)));
        assert_eq!(decoded, string);
    }

    #[test]
    fn nan_float_value_is_an_error() {
        let value = Value {
            kind: Some(value::Kind::Float(f64::NAN)),
        };
        assert_eq!(decode_value(value), Err(DecodeError::NanFloat));
    }

    #[test]
    fn nan_float_in_event_data_rejects_the_record() {
        let proto = EventWrapper {
            event: Some(Event::Log(Log {
                value: Some(Value {
                    kind: Some(value::Kind::Float(f64::NAN)),
                }),
                ..Log::default()
            })),
        };
        assert_eq!(
            crate::event::Event::try_from(proto),
            Err(DecodeError::NanFloat)
        );
    }

    #[test]
    fn nan_float_in_metadata_rejects_the_record() {
        let proto = EventWrapper {
            event: Some(Event::Log(Log {
                metadata_full: Some(Metadata {
                    value: Some(Value {
                        kind: Some(value::Kind::Float(f64::NAN)),
                    }),
                    ..Metadata::default()
                }),
                ..Log::default()
            })),
        };
        assert_eq!(
            crate::event::Event::try_from(proto),
            Err(DecodeError::NanFloat)
        );
    }

    #[test]
    fn unknown_event_array_oneof_tag_is_unrecognized_variant() {
        // Field 4 is not a member of `EventArray.events` (logs=1, metrics=2, traces=3).
        // Tag = (4 << 3) | 2 (length-delimited).
        let bytes = bytes::Bytes::from_static(&[34, 0]);
        let proto = EventArray::decode(bytes).expect("unknown field is valid protobuf");
        assert!(proto.events.is_none());
        assert_eq!(
            array::EventArray::try_from(proto),
            Err(DecodeError::UnrecognizedEventVariant)
        );
    }

    #[test]
    fn unknown_event_wrapper_oneof_tag_is_unrecognized_variant() {
        // Field 4 is not a member of `EventWrapper.event` (log=1, metric=2, trace=3).
        let bytes = bytes::Bytes::from_static(&[34, 0]);
        let proto = EventWrapper::decode(bytes).expect("unknown field is valid protobuf");
        assert!(proto.event.is_none());
        assert_eq!(
            crate::event::Event::try_from(proto),
            Err(DecodeError::UnrecognizedEventVariant)
        );
    }

    #[test]
    fn native_histogram_empty_buckets_round_trip() {
        // Empty bucket arrays must retain the encoding selected by the count,
        // independently of the reset hint.
        for (count, zero_count) in [
            (Count::CountInt(u64::MAX), ZeroCount::ZeroCountInt(0)),
            (Count::CountFloat(0.5), ZeroCount::ZeroCountFloat(0.0)),
        ] {
            for reset_hint in 0..=3 {
                let histogram = MetricValue::NativeHistogram(Box::new(NativeHistogram {
                    count: Some(count),
                    zero_count: Some(zero_count),
                    reset_hint,
                    ..Default::default()
                }));
                let value = EventMetricValue::try_from(histogram.clone()).unwrap();
                assert_eq!(MetricValue::from(value), histogram);
            }
        }
    }
}
