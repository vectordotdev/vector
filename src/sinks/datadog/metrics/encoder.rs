use std::{
    cmp,
    io::{self, Write},
    mem,
    sync::{Arc, LazyLock, OnceLock},
};

use bytes::{BufMut, Bytes};
use chrono::{DateTime, Utc};
use datadog_proto::agentpayload as ddmetric_proto;
use prost_reflect::DescriptorPool;
use snafu::Snafu;
use vector_common::constants::ZSTD_SMALL_INPUT_THRESHOLD;
use vector_lib::{
    EstimatedJsonEncodedSizeOf,
    config::{LogSchema, log_schema, telemetry},
    event::{
        DatadogMetricOriginMetadata, EventFinalizers, Finalizable, Metric, MetricTags, MetricValue,
        metric::MetricSketch,
    },
    metrics::AgentDDSketch,
    request_metadata::GroupedCountByteSize,
};

use super::config::{DatadogMetricsEndpoint, SeriesApiVersion};
use crate::{
    common::datadog::DATADOG_METRIC_RESOURCE_TAG_PREFIX,
    sinks::util::{
        Compression, Compressor, encode_metric_tag, encode_namespace, request_builder::EncodeResult,
    },
};

pub(super) const ORIGIN_CATEGORY_VALUE: u32 = 11;

const DEFAULT_DD_ORIGIN_PRODUCT_VALUE: u32 = 14;

pub(super) static ORIGIN_PRODUCT_VALUE: LazyLock<u32> = LazyLock::new(|| {
    option_env!("DD_ORIGIN_PRODUCT")
        .map(|p| {
            p.parse::<u32>()
                .expect("Env var DD_ORIGIN_PRODUCT must be an unsigned 32 bit integer.")
        })
        .unwrap_or(DEFAULT_DD_ORIGIN_PRODUCT_VALUE)
});

#[derive(Debug, Snafu)]
pub(super) enum EncoderError {
    #[snafu(display(
        "Invalid metric value '{}' was given; '{}' expected",
        metric_value,
        expected
    ))]
    InvalidMetric {
        expected: &'static str,
        metric_value: &'static str,
    },

    // Currently, the only time `prost` ever emits `EncodeError` is when there is insufficient
    // buffer capacity, so we don't need to hold on to the error, and we can just hardcode this.
    #[snafu(display(
        "Failed to encode sketch metric to Protocol Buffers: insufficient buffer capacity."
    ))]
    ProtoEncodingFailed,
}

impl EncoderError {
    /// Gets the telemetry-friendly string version of this error.
    ///
    /// The value will be a short string with only lowercase letters and underscores.
    pub(super) const fn as_error_type(&self) -> &'static str {
        match self {
            Self::InvalidMetric { .. } => "invalid_metric",
            Self::ProtoEncodingFailed => "failed_to_encode_sketch",
        }
    }
}

pub(super) type MetricEncodeError = (EncoderError, EventFinalizers);

#[derive(Debug, Snafu)]
pub(super) enum FinishError {
    #[snafu(display(
        "Failure occurred during writing to or finalizing the compressor: {}",
        source
    ))]
    CompressionFailed {
        source: io::Error,
        finalizers: EventFinalizers,
    },

    #[snafu(display("Finished payload exceeded the (un)compressed size limits"))]
    TooLarge {
        metrics: Vec<Metric>,
        recommended_splits: usize,
    },

    #[snafu(display("Failed to encode V3 payload to Protocol Buffers: {}", source))]
    V3EncodingFailed {
        source: protobuf::Error,
        finalizers: EventFinalizers,
    },
}

impl FinishError {
    /// Gets the telemetry-friendly string version of this error.
    ///
    /// The value will be a short string with only lowercase letters and underscores.
    pub(super) const fn as_error_type(&self) -> &'static str {
        match self {
            Self::CompressionFailed { .. } => "compression_failed",
            Self::TooLarge { .. } => "too_large",
            Self::V3EncodingFailed { .. } => "v3_encoding_failed",
        }
    }
}

struct EncoderState {
    writer: Compressor,
    written: usize,
    /// Upper bound on uncompressed bytes sitting in the compressor's internal buffer (written but
    /// not yet flushed to `writer.get_ref()`). Zstd buffers up to 128 KB per block.
    /// Since `get_ref().len()` only
    /// reflects bytes that have been flushed through all layers, we track this bound to avoid
    /// underestimating the compressed payload size.
    ///
    /// Increases by `n` on each write. Resets to `n` when a new compressed block is detected in
    /// `writer.get_ref()` (the triggering write may straddle the block boundary, so `n` is a safe
    /// upper bound on what remains buffered after the flush).
    buffered_bound: usize,
    buf: Vec<u8>,
    processed: Vec<Metric>,
    byte_size: GroupedCountByteSize,
}

impl Default for EncoderState {
    fn default() -> Self {
        Self {
            writer: Compression::zstd_default().into(),
            written: 0,
            buffered_bound: 0,
            buf: Vec::with_capacity(1024),
            processed: Vec::new(),
            byte_size: telemetry().create_request_count_byte_size(),
        }
    }
}

pub(super) struct DatadogMetricsEncoder {
    endpoint: DatadogMetricsEndpoint,
    default_namespace: Option<Arc<str>>,
    uncompressed_limit: usize,
    compressed_limit: usize,

    state: EncoderState,
    log_schema: &'static LogSchema,

    origin_product_value: u32,
}

impl DatadogMetricsEncoder {
    /// Creates a new `DatadogMetricsEncoder` for the given endpoint.
    pub(super) fn new(endpoint: DatadogMetricsEndpoint, default_namespace: Option<String>) -> Self {
        let payload_limits = endpoint.payload_limits();

        Self {
            endpoint,
            default_namespace: default_namespace.map(Arc::from),
            uncompressed_limit: payload_limits.uncompressed,
            compressed_limit: payload_limits.compressed,
            state: EncoderState::default(),
            log_schema: log_schema(),
            origin_product_value: *ORIGIN_PRODUCT_VALUE,
        }
    }
}

#[cfg(test)]
impl DatadogMetricsEncoder {
    /// Creates a new `DatadogMetricsEncoder` for the given endpoint, with specific payload limits.
    ///
    /// Only available in tests; production code always uses the API-defined limits via `new`.
    pub(super) fn with_payload_limits(
        endpoint: DatadogMetricsEndpoint,
        default_namespace: Option<String>,
        uncompressed_limit: usize,
        compressed_limit: usize,
    ) -> Self {
        Self {
            endpoint,
            default_namespace: default_namespace.map(Arc::from),
            uncompressed_limit,
            compressed_limit,
            state: EncoderState::default(),
            log_schema: log_schema(),
            origin_product_value: *ORIGIN_PRODUCT_VALUE,
        }
    }

    /// Returns the current `buffered_bound` value for white-box testing of zstd block-flush reset.
    fn buffered_bound(&self) -> usize {
        self.state.buffered_bound
    }
}

impl DatadogMetricsEncoder {
    fn reset_state(&mut self) -> EncoderState {
        mem::take(&mut self.state)
    }

    fn encode_single_metric(&mut self, metric: &Metric) -> Result<bool, EncoderError> {
        // We take special care in this method to capture errors which are not indicative of the
        // metric itself causing a failure in order to be able to return the metric to the caller.
        // The contract of the encoder is such that when an encoding attempt fails for normal
        // reasons, like being out of room, we give back the metric so the caller can finalize the
        // previously encoded metrics and then reset and try again to encode.
        //
        // If the encoder is in a persistent bad state, they'll get back a proper error when calling
        // `finish`, so they eventually get an error, we just make sure they can tidy up before that
        // and avoid needlessly dropping metrics due to unrelated errors.

        // Clear our temporary buffer before any encoding.
        self.state.buf.clear();

        self.state
            .byte_size
            .add_event(metric, metric.estimated_json_encoded_size_of());

        // For V2 Series metrics, and Sketches: We encode a single Series or Sketch metric incrementally,
        // which means that we specifically write it as if we were writing a single field entry in the
        // overall `SketchPayload` message or `MetricPayload` type.
        //
        // By doing so, we can encode multiple metrics and concatenate all the buffers, and have the
        // resulting buffer appear as if it's a normal `<>Payload` message with a bunch of repeats
        // of the `sketches` / `series` field.
        //
        // Crucially, this code works because `SketchPayload` has two fields -- metadata and sketches --
        // and we never actually set the metadata field... so the resulting message generated overall
        // for `SketchPayload` with a single sketch looks just like as if we literally wrote out a
        // single value for the given field.
        //
        // Similarly, `MetricPayload` has a single repeated `series` field.

        match self.endpoint {
            // V2 Series metrics are encoded via ProtoBuf, in an incremental fashion.
            DatadogMetricsEndpoint::Series(SeriesApiVersion::V2) => match metric.value() {
                MetricValue::Counter { .. }
                | MetricValue::Gauge { .. }
                | MetricValue::Set { .. }
                | MetricValue::AggregatedSummary { .. } => {
                    let series_proto = series_to_proto_message(
                        metric,
                        &self.default_namespace,
                        self.log_schema,
                        self.origin_product_value,
                    )?;

                    encode_proto_key_and_message(
                        series_proto,
                        get_series_payload_series_field_number(),
                        &mut self.state.buf,
                    )?;
                }
                value => {
                    return Err(EncoderError::InvalidMetric {
                        expected: "series",
                        metric_value: value.as_name(),
                    });
                }
            },
            // V3 metrics must be routed to DatadogMetricsV3Encoder.
            DatadogMetricsEndpoint::Series(SeriesApiVersion::V3) => {
                return Err(EncoderError::InvalidMetric {
                    expected: "v2 series",
                    metric_value: "v3",
                });
            }
            // Sketches are encoded via ProtoBuf, also in an incremental fashion.
            DatadogMetricsEndpoint::Sketches => match metric.value() {
                MetricValue::Sketch { sketch } => match sketch {
                    MetricSketch::AgentDDSketch(ddsketch) => {
                        if let Some(sketch_proto) = sketch_to_proto_message(
                            metric,
                            ddsketch,
                            &self.default_namespace,
                            self.log_schema,
                            self.origin_product_value,
                        ) {
                            encode_proto_key_and_message(
                                sketch_proto,
                                get_sketch_payload_sketches_field_number(),
                                &mut self.state.buf,
                            )?;
                        } else {
                            // If the sketch was empty, that's fine too
                        }
                    }
                },
                value => {
                    return Err(EncoderError::InvalidMetric {
                        expected: "sketches",
                        metric_value: value.as_name(),
                    });
                }
            },
        }

        // Try and see if our temporary buffer can be written to the compressor.
        Ok(self.try_compress_buffer().unwrap_or(false))
    }

    fn try_compress_buffer(&mut self) -> io::Result<bool> {
        let n = self.state.buf.len();

        // If we're over our uncompressed size limit with this metric, inform the caller.
        if self.state.written + n > self.uncompressed_limit {
            return Ok(false);
        }

        // Calculating the compressed size is slightly more tricky, because we can only speculate
        // about how many bytes it would take when compressed.  If we write into the compressor, we
        // can't back out that write, even if we manually modify the underlying Vec<u8>, as the
        // compressor might have internal state around checksums, etc, that can't be similarly
        // rolled back.
        //
        // Strategy: split the estimate into two parts:
        //   1. Bytes already flushed to the output buffer (`get_ref().len()`) — exact compressed size.
        //   2. Bytes still in the compressor's internal buffer plus this new metric — estimated via
        //      max_compressed_size(buffered_bound + n) (worst-case upper bound).
        //
        // Zstd buffers up to 128 KB per block before flushing to the output.
        // `get_ref().len()` only reflects bytes that have been flushed through all layers.
        // We track `buffered_bound` — an upper bound on uncompressed bytes written but not yet
        // visible in `get_ref()` — and include it in the estimate.
        let flushed_compressed = self.state.writer.get_ref().len();
        if flushed_compressed + max_compressed_size(self.state.buffered_bound + n)
            > self.compressed_limit
        {
            return Ok(false);
        }

        // We should be safe to write our holding buffer to the compressor and store the metric.
        //
        // Update buffered_bound: if a new block appeared in the output (flushed_compressed grew),
        // reset to n — the triggering write may straddle the block boundary, so n is a safe upper
        // bound on what remains buffered.  Otherwise accumulate.
        self.state.writer.write_all(&self.state.buf)?;
        self.state.written += n;
        if self.state.writer.get_ref().len() > flushed_compressed {
            self.state.buffered_bound = n;
        } else {
            self.state.buffered_bound += n;
        }
        Ok(true)
    }

    /// Attempts to encode a single metric into this encoder.
    ///
    /// For some metric types, the metric will be encoded immediately and we will attempt to
    /// compress it.  For some other metric types, we will store the metric until `finish` is
    /// called, due to the inability to incrementally encode them.
    ///
    /// If the metric could not be encoded into this encoder due to hitting the limits on the size
    /// of the encoded/compressed payload, it will be returned via `Ok(Some(Metric))`, otherwise `Ok(None)`
    /// will be returned.
    ///
    /// If `Ok(Some(Metric))` is returned, callers must call `finish` to finalize the payload.
    /// Further calls to `try_encode` without first calling `finish` may or may not succeed.
    ///
    /// # Errors
    ///
    /// If an error is encountered while attempting to encode the metric, an error variant will be returned.
    pub(super) fn try_encode(
        &mut self,
        mut metric: Metric,
    ) -> Result<Option<Metric>, MetricEncodeError> {
        match self.encode_single_metric(&metric) {
            Ok(true) => {
                self.state.processed.push(metric);
                Ok(None)
            }
            Ok(false) => Ok(Some(metric)),
            Err(error) => Err((error, metric.take_finalizers())),
        }
    }

    pub(super) fn finish(&mut self) -> Result<(EncodeResult<Bytes>, Vec<Metric>), FinishError> {
        let raw_bytes_written = self.state.written;
        let byte_size = self.state.byte_size.clone();

        // Consume the encoder state so we can do our final checks and return the necessary data.
        let state = self.reset_state();
        let mut processed = state.processed;
        let payload = state
            .writer
            .finish()
            .map_err(|source| FinishError::CompressionFailed {
                source,
                finalizers: processed.take_finalizers(),
            })?
            .freeze();

        // We should have configured our limits such that if all calls to `try_compress_buffer` have
        // succeeded up until this point, then our payload should be within the limits after
        // finishing the compressor.
        //
        // We're not only double checking that here, but we're figuring out how much bigger than the
        // limit the payload is, if it is indeed bigger, so that we can recommend how many splits
        // should be used to bring the given set of metrics down to chunks that can be encoded
        // without hitting the limits.
        let compressed_splits = payload.len() / self.compressed_limit;
        let uncompressed_splits = state.written / self.uncompressed_limit;
        let recommended_splits = cmp::max(compressed_splits, uncompressed_splits) + 1;

        if recommended_splits == 1 {
            // "One" split means no splits needed: our payload didn't exceed either of the limits.
            Ok((
                EncodeResult::compressed(payload, raw_bytes_written, byte_size),
                processed,
            ))
        } else {
            Err(FinishError::TooLarge {
                metrics: processed,
                recommended_splits,
            })
        }
    }
}

fn generate_proto_metadata(
    maybe_pass_through: Option<&DatadogMetricOriginMetadata>,
    maybe_source_type: Option<&str>,
    origin_product_value: u32,
) -> Option<ddmetric_proto::Metadata> {
    generate_origin_metadata(maybe_pass_through, maybe_source_type, origin_product_value).map(
        |origin| {
            if origin.product().is_none()
                || origin.category().is_none()
                || origin.service().is_none()
            {
                warn!(
                    message = "Generated sketch origin metadata should have each field set.",
                    product = origin.product(),
                    category = origin.category(),
                    service = origin.service()
                );
            }
            ddmetric_proto::Metadata {
                origin: Some(ddmetric_proto::Origin {
                    metric_type: origin.metric_type().unwrap_or_default(),
                    origin_product: origin.product().unwrap_or_default(),
                    origin_category: origin.category().unwrap_or_default(),
                    origin_service: origin.service().unwrap_or_default(),
                }),
            }
        },
    )
}

fn protobuf_descriptors() -> &'static DescriptorPool {
    static PROTOBUF_FDS: OnceLock<DescriptorPool> = OnceLock::new();
    PROTOBUF_FDS.get_or_init(|| {
        DescriptorPool::decode(datadog_proto::DESCRIPTOR_BYTES).expect(
            "should not fail to decode protobuf file descriptor set generated from datadog-proto",
        )
    })
}

fn get_sketch_payload_sketches_field_number() -> u32 {
    static SKETCH_PAYLOAD_SKETCHES_FIELD_NUM: OnceLock<u32> = OnceLock::new();
    *SKETCH_PAYLOAD_SKETCHES_FIELD_NUM.get_or_init(|| {
        let descriptors = protobuf_descriptors();
        let descriptor = descriptors
            .get_message_by_name("datadog.agentpayload.SketchPayload")
            .expect("should not fail to find `SketchPayload` message in descriptor pool");

        descriptor
            .get_field_by_name("sketches")
            .map(|field| field.number())
            .expect("`sketches` field must exist in `SketchPayload` message")
    })
}

fn get_series_payload_series_field_number() -> u32 {
    static SERIES_PAYLOAD_SERIES_FIELD_NUM: OnceLock<u32> = OnceLock::new();
    *SERIES_PAYLOAD_SERIES_FIELD_NUM.get_or_init(|| {
        let descriptors = protobuf_descriptors();
        let descriptor = descriptors
            .get_message_by_name("datadog.agentpayload.MetricPayload")
            .expect("should not fail to find `MetricPayload` message in descriptor pool");

        descriptor
            .get_field_by_name("series")
            .map(|field| field.number())
            .expect("`series` field must exist in `MetricPayload` message")
    })
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::ref_option,
    reason = "Preserve the current parameter type and caller contracts during the lint rollout."
)]
fn sketch_to_proto_message(
    metric: &Metric,
    ddsketch: &AgentDDSketch,
    default_namespace: &Option<Arc<str>>,
    log_schema: &'static LogSchema,
    origin_product_value: u32,
) -> Option<ddmetric_proto::sketch_payload::Sketch> {
    if ddsketch.is_empty() {
        return None;
    }

    let name = get_namespaced_name(metric, default_namespace);
    let ts = encode_timestamp(metric.timestamp());
    let metric_tags = metric.tags();
    let host_key = log_schema.host_key().map(ToString::to_string);
    let host = host_key
        .as_deref()
        .and_then(|key| metric_tags.and_then(|tags| tags.get(key)))
        .unwrap_or_default()
        .to_owned();
    let tags = encode_tag_pairs(
        metric_tags
            .into_iter()
            .flat_map(MetricTags::iter_all)
            .filter(|(name, _)| host_key.as_deref() != Some(*name)),
    );

    let cnt = i64::from(ddsketch.count());
    let min = ddsketch
        .min()
        .expect("min should be present for non-empty sketch");
    let max = ddsketch
        .max()
        .expect("max should be present for non-empty sketch");
    let avg = ddsketch
        .avg()
        .expect("avg should be present for non-empty sketch");
    let sum = ddsketch
        .sum()
        .expect("sum should be present for non-empty sketch");

    let (bins, counts) = ddsketch.bin_map().into_parts();
    let k = bins.into_iter().map(Into::into).collect();
    let n = counts.into_iter().map(Into::into).collect();

    let event_metadata = metric.metadata();
    let metadata = generate_proto_metadata(
        event_metadata.datadog_origin_metadata(),
        event_metadata.source_type(),
        origin_product_value,
    );

    trace!(?metadata, "Generated sketch metadata.");

    Some(ddmetric_proto::sketch_payload::Sketch {
        metric: name,
        tags,
        host,
        distributions: Vec::new(),
        dogsketches: vec![ddmetric_proto::sketch_payload::sketch::Dogsketch {
            ts,
            cnt,
            min,
            max,
            avg,
            sum,
            k,
            n,
        }],
        metadata,
    })
}

/// A metric's interval, in the two forms the series wire formats need.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct SeriesInterval {
    /// Whole seconds for the wire `interval` field, rounded to the nearest second and at least 1.
    pub(super) whole_secs: u32,
    /// Exact seconds, used to scale a rate's value to per-second.
    pub(super) exact_secs: f64,
}

/// Converts a metric's millisecond `interval_ms`, if any, into a [`SeriesInterval`].
pub(super) fn series_interval(metric: &Metric) -> Option<SeriesInterval> {
    metric.interval_ms().map(|interval_ms| {
        let ms = interval_ms.get();
        let rounded_secs = ms / 1000 + u32::from(ms % 1000 >= 500);
        SeriesInterval {
            whole_secs: rounded_secs.max(1),
            exact_secs: f64::from(ms) / 1000.0,
        }
    })
}

/// A metric's tags, split into the three pieces the series wire formats send separately.
pub(super) struct SeriesTags {
    /// Remaining tags, encoded as sorted `key:value` (or bare `key`) strings.
    pub(super) tags: Vec<String>,
    /// Structured `(type, name)` resources, in wire order.
    pub(super) resources: Vec<(String, String)>,
    /// The `source_type_name` tag's value, or empty when absent.
    pub(super) source_type_name: String,
}

/// Splits a metric's tags into resources, `source_type_name`, and the remaining tags
pub(super) fn split_series_tags(metric: &Metric, log_schema: &LogSchema) -> SeriesTags {
    let metric_tags = metric.tags();
    let host_key = log_schema.host_key().map(ToString::to_string);
    let mut resources = vec![];

    if let Some(host_key) = host_key.as_deref() {
        resources.push((
            "host".to_owned(),
            metric_tags
                .and_then(|tags| tags.get(host_key))
                .unwrap_or_default()
                .to_owned(),
        ));
    }

    // The Agent source preserves `device` as a plain tag for v1/v2 compatibility.
    if host_key.as_deref() != Some("device")
        && let Some(device) = metric_tags.and_then(|tags| tags.get("device"))
    {
        resources.push(("device".to_owned(), device.to_owned()));
    }

    let source_type_name = if host_key.as_deref() == Some("source_type_name") {
        String::new()
    } else {
        metric_tags
            .and_then(|tags| tags.get("source_type_name"))
            .unwrap_or_default()
            .to_owned()
    };

    let mut tags = vec![];
    for (tag, value) in metric_tags.into_iter().flat_map(MetricTags::iter_all) {
        if host_key.as_deref() == Some(tag) || matches!(tag, "device" | "source_type_name") {
            continue;
        }

        if let Some(resource_type) = tag
            .strip_prefix(DATADOG_METRIC_RESOURCE_TAG_PREFIX)
            .filter(|resource_type| !resource_type.is_empty())
            && let Some(name) = value.filter(|name| !name.is_empty())
        {
            resources.push((resource_type.to_owned(), name.to_owned()));
        } else {
            tags.push(encode_tag(tag, value));
        }
    }
    tags.sort_unstable();

    SeriesTags {
        tags,
        resources,
        source_type_name,
    }
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::cast_precision_loss,
    reason = "Preserve the existing numeric conversion and precision until its bounds are audited."
)]
#[allow(
    clippy::ref_option,
    reason = "Preserve the current parameter type and caller contracts during the lint rollout."
)]
fn series_to_proto_message(
    metric: &Metric,
    default_namespace: &Option<Arc<str>>,
    log_schema: &'static LogSchema,
    origin_product_value: u32,
) -> Result<ddmetric_proto::metric_payload::MetricSeries, EncoderError> {
    let metric_name = get_namespaced_name(metric, default_namespace);

    let SeriesTags {
        tags,
        resources,
        source_type_name,
    } = split_series_tags(metric, log_schema);

    let resources = resources
        .into_iter()
        .map(|(r#type, name)| ddmetric_proto::metric_payload::Resource { r#type, name })
        .collect();

    let event_metadata = metric.metadata();
    let metadata = generate_proto_metadata(
        event_metadata.datadog_origin_metadata(),
        event_metadata.source_type(),
        origin_product_value,
    );
    trace!(?metadata, "Generated MetricSeries metadata.");

    let timestamp = encode_timestamp(metric.timestamp());

    let maybe_interval = series_interval(metric);

    let (points, metric_type) = match metric.value() {
        MetricValue::Counter { value } => {
            if let Some(interval) = maybe_interval {
                // When an interval is defined, it implies the value should be in a per-second form,
                // so we need to get back to seconds from our milliseconds-based interval, and then
                // divide our value by that amount as well.
                let value = *value / interval.exact_secs;
                (
                    vec![ddmetric_proto::metric_payload::MetricPoint { value, timestamp }],
                    ddmetric_proto::metric_payload::MetricType::Rate,
                )
            } else {
                (
                    vec![ddmetric_proto::metric_payload::MetricPoint {
                        value: *value,
                        timestamp,
                    }],
                    ddmetric_proto::metric_payload::MetricType::Count,
                )
            }
        }
        MetricValue::Set { values } => (
            vec![ddmetric_proto::metric_payload::MetricPoint {
                value: values.len() as f64,
                timestamp,
            }],
            ddmetric_proto::metric_payload::MetricType::Gauge,
        ),
        MetricValue::Gauge { value } => (
            vec![ddmetric_proto::metric_payload::MetricPoint {
                value: *value,
                timestamp,
            }],
            ddmetric_proto::metric_payload::MetricType::Gauge,
        ),
        // NOTE: AggregatedSummary will have been previously split into counters and gauges during normalization
        value => {
            // this case should have already been surfaced by encode_single_metric() so this should never be reached
            return Err(EncoderError::InvalidMetric {
                expected: "series",
                metric_value: value.as_name(),
            });
        }
    };

    Ok(ddmetric_proto::metric_payload::MetricSeries {
        resources,
        metric: metric_name,
        tags,
        points,
        r#type: metric_type.into(),
        unit: event_metadata
            .datadog_metric_unit()
            .unwrap_or_default()
            .to_string(),
        source_type_name,
        interval: maybe_interval.map_or(0, |interval| i64::from(interval.whole_secs)),
        metadata,
    })
}

// Manually write the field tag and then encode the Message payload directly as a length-delimited message.
// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::needless_pass_by_value,
    reason = "Keep ownership and drop timing unchanged during the lint rollout."
)]
fn encode_proto_key_and_message<T, B>(msg: T, tag: u32, buf: &mut B) -> Result<(), EncoderError>
where
    T: prost::Message,
    B: BufMut,
{
    prost::encoding::encode_key(tag, prost::encoding::WireType::LengthDelimited, buf);

    msg.encode_length_delimited(buf)
        .map_err(|_| EncoderError::ProtoEncodingFailed)
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::ref_option,
    reason = "Preserve the current parameter type and caller contracts during the lint rollout."
)]
fn get_namespaced_name(metric: &Metric, default_namespace: &Option<Arc<str>>) -> String {
    encode_namespace(
        metric
            .namespace()
            .or_else(|| default_namespace.as_ref().map(std::convert::AsRef::as_ref)),
        '.',
        metric.name(),
    )
}

fn encode_tag_pairs<'a>(pairs: impl Iterator<Item = (&'a str, Option<&'a str>)>) -> Vec<String> {
    let mut pairs: Vec<_> = pairs.map(|(name, value)| encode_tag(name, value)).collect();
    pairs.sort_unstable();
    pairs
}

fn encode_tag(name: &str, value: Option<&str>) -> String {
    let mut encoded = String::new();
    encode_metric_tag(&mut encoded, name, value);
    encoded
}

fn encode_timestamp(timestamp: Option<DateTime<Utc>>) -> i64 {
    if let Some(ts) = timestamp {
        ts.timestamp()
    } else {
        Utc::now().timestamp()
    }
}

// Given the vector source type, return the OriginService value associated with that integration, if any.
fn source_type_to_service(source_type: &str) -> Option<u32> {
    match source_type {
        // In order to preserve consistent behavior, we intentionally don't set origin metadata
        // for the case where the Datadog Agent did not set it.
        "datadog_agent" => None,

        // These are the sources for which metrics truly originated from this Vector instance.
        "apache_metrics" => Some(17),
        "aws_ecs_metrics" => Some(209),
        "eventstoredb_metrics" => Some(210),
        "host_metrics" => Some(211),
        "internal_metrics" => Some(212),
        "mongodb_metrics" => Some(111),
        "nginx_metrics" => Some(117),
        "open_telemetry" => Some(213),
        "postgresql_metrics" => Some(128),
        "prometheus_remote_write" => Some(214),
        "prometheus_scrape" => Some(215),
        "statsd" => Some(153),

        // These sources are only capable of receiving metrics with the `native` or `native_json` codec.
        // Generally that means the Origin Metadata will have been set as a pass through.
        // However, if the upstream Vector instance did not set Origin Metadata (for example if it is an
        // older version version), we will at least set the OriginProduct and OriginCategory.
        "kafka" | "nats" | "redis" | "gcp_pubsub" | "http_client" | "http_server" | "vector"
        | "pulsar" => Some(0),

        // This scenario should not occur- if it does it means we added a source that deals with metrics,
        // and did not update this function.
        // But if it does occur, by setting the Service value to be undefined, we at least populate the
        // OriginProduct and OriginCategory.
        _ => {
            debug!(
                "Source {source_type} OriginService value is undefined! This source needs to be properly mapped to a Service value."
            );
            Some(0)
        }
    }
}

/// Determine the correct Origin metadata values to use depending on if they have been
/// set already upstream or not. The generalized struct `DatadogMetricOriginMetadata` is
/// utilized in this function, which allows the series and sketch encoding to call and map
/// the result appropriately for the given protocol they operate on.
pub(super) fn generate_origin_metadata(
    maybe_pass_through: Option<&DatadogMetricOriginMetadata>,
    maybe_source_type: Option<&str>,
    origin_product_value: u32,
) -> Option<DatadogMetricOriginMetadata> {
    let no_value = 0;

    // An upstream vector source or a transform has set the origin metadata already.
    // Currently this is only possible by these scenarios:
    //     - `datadog_agent` source receiving the metadata on ingested metrics
    //     - `vector` source receiving events with EventMetadata that already has the origins set
    //     - A metrics source configured with the `native` or `native_json` codecs, where the upstream
    //       Vector instance enriched the EventMetadata with Origin metadata.
    //     - `log_to_metric` transform set the OriginService in the EventMetadata when it creates
    //        the new metric.
    if let Some(pass_through) = maybe_pass_through {
        Some(
            DatadogMetricOriginMetadata::new(
                pass_through.product().or(Some(origin_product_value)),
                pass_through.category().or(Some(ORIGIN_CATEGORY_VALUE)),
                pass_through.service().or(Some(no_value)),
            )
            .with_metric_type(pass_through.metric_type()),
        )

    // No metadata has been set upstream
    } else {
        maybe_source_type.and_then(|source_type| {
            // Only set the metadata if the source is a metric source we should set it for.
            // In order to preserve consistent behavior, we intentionally don't set origin metadata
            // for the case where the Datadog Agent did not set it.
            source_type_to_service(source_type).map(|origin_service_value| {
                DatadogMetricOriginMetadata::new(
                    Some(origin_product_value),
                    Some(ORIGIN_CATEGORY_VALUE),
                    Some(origin_service_value),
                )
            })
        })
    }
}

/// Returns the worst-case zstd compressed size of `n` uncompressed bytes.
///
/// This uses the same formula as `ZSTD_compressBound` from the zstd C library.
const fn max_compressed_size(n: usize) -> usize {
    // zstd_safe::compress_bound is not const, so we use the same formula it uses
    // internally: srcSize + (srcSize >> 8) + small correction for inputs < 128 KB.
    n + (n >> 8)
        + if n < ZSTD_SMALL_INPUT_THRESHOLD {
            (ZSTD_SMALL_INPUT_THRESHOLD - n) >> 11
        } else {
            0
        }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::{num::NonZeroU32, sync::Arc};

    use bytes::{BufMut, Bytes};
    use chrono::{DateTime, TimeZone, Timelike, Utc};
    use proptest::{
        arbitrary::any, collection::btree_map, num::f64::POSITIVE as ARB_POSITIVE_F64, prop_assert,
        proptest, strategy::Strategy, string::string_regex,
    };
    use prost::Message;
    use vector_common::decompression::CappedDecoder;
    use vector_lib::{
        config::{LogSchema, log_schema},
        event::{
            DatadogMetricOriginMetadata, EventMetadata, Metric, MetricKind, MetricTags,
            MetricValue,
            metric::{MetricSketch, TagValue},
        },
        metric_tags,
        metrics::AgentDDSketch,
    };

    use super::{
        DatadogMetricsEncoder, EncoderError, SeriesInterval, ddmetric_proto,
        encode_proto_key_and_message, encode_tag_pairs, encode_timestamp,
        get_sketch_payload_sketches_field_number, max_compressed_size, series_interval,
        series_to_proto_message, sketch_to_proto_message,
    };
    use crate::sinks::{
        datadog::metrics::{
            config::{DatadogMetricsEndpoint, SeriesApiVersion},
            encoder::{DEFAULT_DD_ORIGIN_PRODUCT_VALUE, ORIGIN_PRODUCT_VALUE},
        },
        util::{Compression, Compressor},
    };

    fn get_simple_counter() -> Metric {
        let value = MetricValue::Counter { value: 3.14 };
        Metric::new("basic_counter", MetricKind::Incremental, value).with_timestamp(Some(ts()))
    }

    fn get_simple_counter_with_metadata(metadata: EventMetadata) -> Metric {
        let value = MetricValue::Counter { value: 3.14 };
        Metric::new_with_metadata("basic_counter", MetricKind::Incremental, value, metadata)
            .with_timestamp(Some(ts()))
    }

    fn get_simple_rate_counter(value: f64, interval_ms: u32) -> Metric {
        let value = MetricValue::Counter { value };
        Metric::new("basic_counter", MetricKind::Incremental, value)
            .with_timestamp(Some(ts()))
            .with_interval_ms(NonZeroU32::new(interval_ms))
    }

    fn get_simple_sketch() -> Metric {
        let mut ddsketch = AgentDDSketch::with_agent_defaults();
        ddsketch.insert(3.14);
        Metric::new("basic_counter", MetricKind::Incremental, ddsketch.into())
            .with_timestamp(Some(ts()))
    }

    fn get_compressed_empty_sketches_payload() -> Bytes {
        Compressor::from(Compression::zstd_default())
            .finish()
            .expect("should not fail")
            .freeze()
    }

    fn get_compressed_empty_series_v2_payload() -> Bytes {
        Compressor::from(Compression::zstd_default())
            .finish()
            .expect("should not fail")
            .freeze()
    }

    /// Compresses `n` bytes of high-entropy (worst-case for compression) data and returns the
    /// total output size after `finish()`.
    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(
        clippy::cast_possible_truncation,
        reason = "Preserve the existing numeric conversion until its bounds and overflow behavior are audited."
    )]
    fn total_compressed_len(n: usize) -> usize {
        // Xorshift64 — period 2^64-1, passes BigCrush, produces statistically random bytes
        // that zstd cannot compress significantly.
        let mut state = 0xdead_beef_cafe_babe_u64;
        let data: Vec<u8> = (0..n)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        let mut compressor = Compressor::from(Compression::zstd_default());
        compressor.write_all(&data).expect("write should succeed");
        compressor.finish().expect("finish should succeed").len()
    }

    /// Validates that `max_compressed_size(n)` is a true upper bound on the compressed bytes
    /// attributable to `n` uncompressed bytes.
    ///
    /// We measure `total_compressed_len(n) - total_compressed_len(0)` to strip the fixed frame
    /// overhead (header + trailer) written regardless of input size, isolating the bytes
    /// contributed by the data itself.
    #[test]
    fn max_compressed_size_is_upper_bound() {
        // Include sizes around the zstd block boundary: 131 072 bytes.
        let test_sizes = [
            0, 1, 100, 1_000, 16_383, 16_384, 16_385, 32_767, 32_768, 131_071, 131_072, 131_073,
            500_000,
        ];

        let zstd_frame = total_compressed_len(0);

        // The formula must not overestimate by more than 1% of input + 64 bytes (a small
        // constant that covers the zstd correction term for very small inputs).
        let max_slack = |n: usize| n / 100 + 64;

        for &n in &test_sizes {
            let actual_zstd = total_compressed_len(n) - zstd_frame;
            let max_zstd = max_compressed_size(n);
            assert!(
                actual_zstd <= max_zstd,
                "zstd n={n}: formula underestimates: actual={actual_zstd} > max={max_zstd}"
            );
            assert!(
                max_zstd - actual_zstd <= max_slack(n),
                "zstd n={n}: formula overestimates: slack={} > {}",
                max_zstd - actual_zstd,
                max_slack(n)
            );
        }
    }

    fn ts() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2018, 11, 14, 8, 9, 10)
            .single()
            .and_then(|t| t.with_nanosecond(11))
            .expect("invalid timestamp")
    }

    fn tags() -> MetricTags {
        metric_tags! {
            "normal_tag" => "value",
            "true_tag" => "true",
            "empty_tag" => TagValue::Bare,
            "multi_value" => "one",
            "multi_value" => "two",
        }
    }

    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(
        clippy::ref_option,
        reason = "Preserve the current parameter type and caller contracts during the lint rollout."
    )]
    fn encode_sketches_normal<B>(
        metrics: &[Metric],
        default_namespace: &Option<Arc<str>>,
        log_schema: &'static LogSchema,
        buf: &mut B,
    ) where
        B: BufMut,
    {
        let mut sketches = Vec::new();
        for metric in metrics {
            let MetricValue::Sketch { sketch } = metric.value() else {
                panic!("must be sketch")
            };
            match sketch {
                MetricSketch::AgentDDSketch(ddsketch) => {
                    if let Some(sketch) =
                        sketch_to_proto_message(metric, ddsketch, default_namespace, log_schema, 14)
                    {
                        sketches.push(sketch);
                    }
                }
            }
        }

        let sketch_payload = ddmetric_proto::SketchPayload {
            metadata: None,
            sketches,
        };

        // Now try encoding this sketch payload, and then try to compress it.
        sketch_payload.encode(buf).unwrap();
    }

    #[test]
    fn test_encode_tag_pairs() {
        let tags = tags();
        assert_eq!(
            encode_tag_pairs(tags.iter_all()),
            vec![
                "empty_tag",
                "multi_value:one",
                "multi_value:two",
                "normal_tag:value",
                "true_tag:true",
            ]
        );
    }

    #[test]
    fn sketch_tags_exclude_host_and_preserve_all_other_values() {
        let metric = get_simple_sketch().with_tags(Some(metric_tags! {
            "host" => "example.com",
            "bare" => TagValue::Bare,
            "multi" => "one",
            "multi" => "two",
            "normal" => "value",
        }));
        let MetricValue::Sketch {
            sketch: MetricSketch::AgentDDSketch(ddsketch),
        } = metric.value()
        else {
            panic!("must be an AgentDDSketch")
        };

        let sketch = sketch_to_proto_message(&metric, ddsketch, &None, log_schema(), 14).unwrap();

        assert_eq!(sketch.host, "example.com");
        assert_eq!(
            sketch.tags,
            vec!["bare", "multi:one", "multi:two", "normal:value"]
        );
    }

    #[test]
    fn test_encode_timestamp() {
        assert_eq!(encode_timestamp(None), Utc::now().timestamp());
        assert_eq!(encode_timestamp(Some(ts())), 1_542_182_950);
    }

    #[test]
    fn encode_resource_tags_as_v2_resources() {
        let metric = get_simple_counter().with_tags(Some(metric_tags! {
            "resource.database_instance" => "mongo-repro-01",
            "resource.database_instance" => "custom",
            "resource.aws_docdb_cluster" => "docdb-cluster",
            "resource.owner" => "payments",
            "abc.def.ghi" => "database_name:mongo_potatoes",
        }));

        let series_proto = series_to_proto_message(
            &metric,
            &None,
            log_schema(),
            DEFAULT_DD_ORIGIN_PRODUCT_VALUE,
        )
        .unwrap();

        assert!(series_proto.resources.iter().any(|resource| {
            resource.r#type == "database_instance" && resource.name == "mongo-repro-01"
        }));
        assert!(series_proto.resources.iter().any(|resource| {
            resource.r#type == "aws_docdb_cluster" && resource.name == "docdb-cluster"
        }));
        assert!(series_proto.resources.iter().any(|resource| {
            resource.r#type == "database_instance" && resource.name == "custom"
        }));
        assert!(
            series_proto
                .resources
                .iter()
                .any(|resource| resource.r#type == "owner" && resource.name == "payments")
        );
        assert_eq!(
            series_proto.tags,
            vec!["abc.def.ghi:database_name:mongo_potatoes"]
        );
    }

    #[test]
    fn encode_multi_value_resource_tags_and_preserve_bare_tags() {
        let mut tags = MetricTags::default();
        tags.insert(
            "resource.database_instance".into(),
            TagValue::Value("mongo-repro-01".into()),
        );
        tags.insert(
            "resource.database_instance".into(),
            TagValue::Value("mongo-repro-02".into()),
        );
        tags.insert("resource.database_instance".into(), TagValue::Bare);
        tags.insert("resource.bare_only".into(), TagValue::Bare);
        tags.insert("resource.".into(), "missing-type");
        tags.insert("resource.empty".into(), "");

        let metric = get_simple_counter().with_tags(Some(tags));

        let series_proto = series_to_proto_message(
            &metric,
            &None,
            log_schema(),
            DEFAULT_DD_ORIGIN_PRODUCT_VALUE,
        )
        .unwrap();

        let database_instances: Vec<_> = series_proto
            .resources
            .iter()
            .filter(|resource| resource.r#type == "database_instance")
            .map(|resource| resource.name.as_str())
            .collect();
        assert_eq!(database_instances, vec!["mongo-repro-01", "mongo-repro-02"]);
        assert!(
            !series_proto
                .resources
                .iter()
                .any(|resource| resource.r#type == "bare_only")
        );
        assert_eq!(
            series_proto.tags,
            vec![
                "resource.:missing-type",
                "resource.bare_only",
                "resource.database_instance",
                "resource.empty:",
            ]
        );
    }

    #[test]
    fn encode_resource_tag_from_any_source_as_v2_resource() {
        let metric = get_simple_counter().with_tags(Some(metric_tags! {
            "resource.database_instance" => "mongo-repro-01",
        }));

        let series_proto = series_to_proto_message(
            &metric,
            &None,
            log_schema(),
            DEFAULT_DD_ORIGIN_PRODUCT_VALUE,
        )
        .unwrap();

        assert!(series_proto.resources.iter().any(|resource| {
            resource.r#type == "database_instance" && resource.name == "mongo-repro-01"
        }));
        assert_eq!(series_proto.tags, [] as [std::string::String; 0]);
    }

    #[test]
    fn incorrect_metric_for_endpoint_causes_error() {
        // Series metrics can't go to the sketches endpoint.
        let mut sketch_encoder = DatadogMetricsEncoder::new(DatadogMetricsEndpoint::Sketches, None);
        let series_result = sketch_encoder.try_encode(get_simple_counter());
        assert!(matches!(
            series_result.err(),
            Some((EncoderError::InvalidMetric { .. }, _))
        ));

        // And sketches can't go to the series endpoint.
        let mut series_v2_encoder =
            DatadogMetricsEncoder::new(DatadogMetricsEndpoint::Series(SeriesApiVersion::V2), None);
        let sketch_result = series_v2_encoder.try_encode(get_simple_sketch());
        assert!(matches!(
            sketch_result.err(),
            Some((EncoderError::InvalidMetric { .. }, _))
        ));
    }

    // https://github.com/vectordotdev/vector/issues/23659
    #[test]
    fn encode_counter_with_interval_as_rate() {
        // When a counter explicitly has an interval, we need to encode it as a rate. This means
        // dividing the value by the interval (in seconds) and setting the metric type so that when
        // it lands on the DD side, they can multiply the value by the interval (in seconds) and get
        // back the correct total value for that time period.

        let value = 423.1331;
        let interval_ms = 10000;
        let rate_counter = get_simple_rate_counter(value, interval_ms);
        let expected_value = value / f64::from(interval_ms / 1000);
        let expected_interval = interval_ms / 1000;

        // series v2
        {
            let series_proto = series_to_proto_message(
                &rate_counter,
                &None,
                log_schema(),
                DEFAULT_DD_ORIGIN_PRODUCT_VALUE,
            )
            .unwrap();
            assert_eq!(series_proto.r#type, 2);
            assert_eq!(series_proto.interval, i64::from(expected_interval));
            assert_eq!(series_proto.points.len(), 1);
            assert_eq!(series_proto.points[0].value, expected_value);
        }
    }

    #[test]
    fn series_interval_rounds_wire_field_and_keeps_exact_seconds() {
        let cases = [
            (1, 1, 0.001),
            (500, 1, 0.5),
            (1_000, 1, 1.0),
            (1_499, 1, 1.499),
            (1_500, 2, 1.5),
            (10_000, 10, 10.0),
            (u32::MAX, 4_294_967, 4_294_967.295),
        ];
        for (interval_ms, whole_secs, exact_secs) in cases {
            let metric = get_simple_rate_counter(1.0, interval_ms);
            assert_eq!(
                series_interval(&metric),
                Some(SeriesInterval {
                    whole_secs,
                    exact_secs
                }),
                "interval_ms = {interval_ms}"
            );
        }
        assert_eq!(series_interval(&get_simple_counter()), None);
    }

    #[test]
    fn encode_counter_with_fractional_second_interval_as_rate() {
        for (value, interval_ms, expected_value, expected_interval) in
            [(10.0, 500, 20.0, 1), (3.0, 1_500, 2.0, 2)]
        {
            let series_proto = series_to_proto_message(
                &get_simple_rate_counter(value, interval_ms),
                &None,
                log_schema(),
                DEFAULT_DD_ORIGIN_PRODUCT_VALUE,
            )
            .unwrap();
            assert_eq!(series_proto.r#type, 2, "interval_ms = {interval_ms}");
            assert_eq!(
                series_proto.interval, expected_interval,
                "interval_ms = {interval_ms}"
            );
            assert_eq!(series_proto.points.len(), 1);
            assert_eq!(
                series_proto.points[0].value, expected_value,
                "interval_ms = {interval_ms}"
            );
        }
    }

    // https://github.com/vectordotdev/vector/issues/23659
    #[test]
    fn encode_non_rate_metric_with_interval() {
        // It is possible that the Agent sends Gauges with an interval set. This
        // Occurs when the origin of the metric is Dogstatsd, where the interval
        // is set to 10.

        let value = 423.1331;
        let interval_ms = 10000;

        let gauge = Metric::new(
            "basic_gauge",
            MetricKind::Incremental,
            MetricValue::Gauge { value },
        )
        .with_timestamp(Some(ts()))
        .with_interval_ms(NonZeroU32::new(interval_ms));

        let expected_value = value; // For gauge, the value should not be modified by interval
        let expected_interval = interval_ms / 1000;

        // series v2
        {
            let series_proto = series_to_proto_message(
                &gauge,
                &None,
                log_schema(),
                DEFAULT_DD_ORIGIN_PRODUCT_VALUE,
            )
            .unwrap();
            assert_eq!(series_proto.r#type, 3);
            assert_eq!(series_proto.interval, i64::from(expected_interval));
            assert_eq!(series_proto.points.len(), 1);
            assert_eq!(series_proto.points[0].value, expected_value);
        }
    }

    #[test]
    fn encode_origin_metadata_pass_through() {
        let product = 10;
        let category = 11;
        let service = 9;

        let event_metadata = EventMetadata::default()
            .with_origin_metadata(
                DatadogMetricOriginMetadata::new(Some(product), Some(category), Some(service))
                    .with_metric_type(Some(9)),
            )
            .with_datadog_metric_unit("byte".to_string());
        let counter = get_simple_counter_with_metadata(event_metadata);

        // series v2
        {
            let series_proto = series_to_proto_message(
                &counter,
                &None,
                log_schema(),
                DEFAULT_DD_ORIGIN_PRODUCT_VALUE,
            )
            .unwrap();

            let generated_origin = series_proto.metadata.unwrap().origin.unwrap();
            assert_eq!(generated_origin.metric_type, 9);
            assert_eq!(generated_origin.origin_product, product);
            assert_eq!(generated_origin.origin_category, category);
            assert_eq!(generated_origin.origin_service, service);
            assert_eq!(series_proto.unit, "byte");
        }
    }

    #[test]
    fn encode_origin_metadata_vector_sourced() {
        let product = *ORIGIN_PRODUCT_VALUE;

        let category = 11;
        let service = 153;

        let mut counter = get_simple_counter();

        counter.metadata_mut().set_source_type("statsd");

        // series v2
        {
            let series_proto = series_to_proto_message(
                &counter,
                &None,
                log_schema(),
                DEFAULT_DD_ORIGIN_PRODUCT_VALUE,
            )
            .unwrap();

            let generated_origin = series_proto.metadata.unwrap().origin.unwrap();
            assert_eq!(generated_origin.origin_product, product);
            assert_eq!(generated_origin.origin_category, category);
            assert_eq!(generated_origin.origin_service, service);
        }
    }

    #[test]
    fn encode_single_series_v2_metric_with_default_limits() {
        // This is a simple test where we ensure that a single metric, with the default limits, can
        // be encoded without hitting any errors.
        let mut encoder =
            DatadogMetricsEncoder::new(DatadogMetricsEndpoint::Series(SeriesApiVersion::V2), None);
        let counter = get_simple_counter();
        let expected = counter.clone();

        // Encode the counter.
        let result = encoder.try_encode(counter);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), None);

        // Finish the payload, make sure we got what we came for.
        let result = encoder.finish();
        assert!(result.is_ok());

        let (_payload, mut processed) = result.unwrap();
        assert_eq!(processed.len(), 1);
        assert_eq!(expected, processed.pop().unwrap());
    }

    #[test]
    fn encode_single_sketch_metric_with_default_limits() {
        // This is a simple test where we ensure that a single metric, with the default limits, can
        // be encoded without hitting any errors.
        let mut encoder = DatadogMetricsEncoder::new(DatadogMetricsEndpoint::Sketches, None);
        let sketch = get_simple_sketch();
        let expected = sketch.clone();

        // Encode the sketch.
        let result = encoder.try_encode(sketch);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), None);

        // Finish the payload, make sure we got what we came for.
        let result = encoder.finish();
        assert!(result.is_ok());

        let (_payload, mut processed) = result.unwrap();
        assert_eq!(processed.len(), 1);
        assert_eq!(expected, processed.pop().unwrap());
    }

    #[test]
    fn encode_empty_sketch() {
        // This is a simple test where we ensure that a single metric, with the default limits, can
        // be encoded without hitting any errors.
        let mut encoder = DatadogMetricsEncoder::new(DatadogMetricsEndpoint::Sketches, None);
        let sketch = Metric::new(
            "empty",
            MetricKind::Incremental,
            AgentDDSketch::with_agent_defaults().into(),
        )
        .with_timestamp(Some(ts()));
        let expected = sketch.clone();

        // Encode the sketch.
        let result = encoder.try_encode(sketch);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), None);

        // Finish the payload, make sure we got what we came for.
        let result = encoder.finish();
        assert!(result.is_ok());

        let (_payload, mut processed) = result.unwrap();
        assert_eq!(processed.len(), 1);
        assert_eq!(expected, processed.pop().unwrap());
    }

    #[test]
    fn encode_multiple_sketch_metrics_normal_vs_incremental() {
        // This tests our incremental sketch encoding against the more straightforward approach of
        // just building/encoding a full `SketchPayload` message.
        let metrics = vec![
            get_simple_sketch(),
            get_simple_sketch(),
            get_simple_sketch(),
        ];

        let mut normal_buf = Vec::new();
        encode_sketches_normal(&metrics, &None, log_schema(), &mut normal_buf);

        let mut incremental_buf = Vec::new();
        for metric in &metrics {
            match metric.value() {
                MetricValue::Sketch { sketch } => match sketch {
                    MetricSketch::AgentDDSketch(ddsketch) => {
                        if let Some(sketch_proto) =
                            sketch_to_proto_message(metric, ddsketch, &None, log_schema(), 14)
                        {
                            encode_proto_key_and_message(
                                sketch_proto,
                                get_sketch_payload_sketches_field_number(),
                                &mut incremental_buf,
                            )
                            .unwrap();
                        }
                    }
                },
                _ => panic!("should be a sketch"),
            }
        }

        assert_eq!(normal_buf, incremental_buf);
    }

    #[test]
    fn default_payload_limits_are_endpoint_aware() {
        let v2 = DatadogMetricsEndpoint::Series(SeriesApiVersion::V2).payload_limits();
        assert_eq!(v2.uncompressed, 5_242_880);
        assert_eq!(v2.compressed, 512_000);

        let sketches = DatadogMetricsEndpoint::Sketches.payload_limits();
        assert_eq!(sketches.uncompressed, 62_914_560);
        assert_eq!(sketches.compressed, 3_200_000);
    }

    #[test]
    fn v2_series_default_limits_split_large_batches() {
        // Simulate a large send and validate that default V2 limits split payloads into multiple
        // requests, while still making forward progress each pass.
        let mut pending = vec![get_simple_counter(); 120_000];
        let mut encoded_batches = 0;
        let mut encoded_metrics = 0;

        while !pending.is_empty() {
            let mut encoder = DatadogMetricsEncoder::new(
                DatadogMetricsEndpoint::Series(SeriesApiVersion::V2),
                None,
            );

            let mut next_pending = Vec::new();
            let mut hit_limit = false;
            for metric in pending.drain(..) {
                match encoder.try_encode(metric) {
                    Ok(None) => {}
                    Ok(Some(returned_metric)) => {
                        hit_limit = true;
                        next_pending.push(returned_metric);
                    }
                    Err((error, _)) => panic!("unexpected encoding error: {error}"),
                }
            }

            let finish_result = encoder.finish();
            assert!(finish_result.is_ok());
            let (_payload, processed) = finish_result.unwrap();
            assert!(
                !processed.is_empty(),
                "encoder should always make progress for a non-empty batch"
            );

            encoded_metrics += processed.len();
            encoded_batches += 1;

            if hit_limit {
                assert!(
                    !next_pending.is_empty(),
                    "hitting limits should leave metrics to process in the next batch"
                );
            }

            pending = next_pending;
        }

        assert_eq!(encoded_metrics, 120_000);
        assert!(
            encoded_batches > 1,
            "expected multiple batches for V2 default limits"
        );
    }

    #[test]
    fn encode_series_v2_breaks_out_when_limit_reached_uncompressed() {
        // We manually create the encoder with an arbitrarily low "uncompressed" limit but high
        // "compressed" limit to exercise the codepath that should avoid encoding a metric when the
        // uncompressed payload would exceed the limit.
        let mut encoder = DatadogMetricsEncoder::with_payload_limits(
            DatadogMetricsEndpoint::Series(SeriesApiVersion::V2),
            None,
            1,
            usize::MAX,
        );

        // Trying to encode a metric that would cause us to exceed our uncompressed limits will
        // _not_ return an error from `try_encode`, but instead will simply return back the metric
        // as it could not be added.
        let counter = get_simple_counter();
        let result = encoder.try_encode(counter.clone());
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), Some(counter));

        // And similarly, since we didn't actually encode a metric, we _should_ be able to finish
        // this payload, but it will be empty and no processed metrics should be returned.
        let result = encoder.finish();
        assert!(result.is_ok());

        let (payload, processed) = result.unwrap();
        assert_eq!(payload.uncompressed_byte_size, 0);
        assert_eq!(
            payload.into_payload(),
            get_compressed_empty_series_v2_payload()
        );
        assert_eq!(processed.len(), 0);
    }

    #[test]
    fn encode_sketches_breaks_out_when_limit_reached_uncompressed() {
        // We manually create the encoder with an arbitrarily low "uncompressed" limit but high
        // "compressed" limit to exercise the codepath that should avoid encoding a metric when the
        // uncompressed payload would exceed the limit.
        let mut encoder = DatadogMetricsEncoder::with_payload_limits(
            DatadogMetricsEndpoint::Sketches,
            None,
            1,
            usize::MAX,
        );

        // Trying to encode a metric that would cause us to exceed our uncompressed limits will
        // _not_ return an error from `try_encode`, but instead will simply return back the metric
        // as it could not be added.
        let sketch = get_simple_sketch();
        let result = encoder.try_encode(sketch.clone());
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), Some(sketch));

        // And similarly, since we didn't actually encode a metric, we _should_ be able to finish
        // this payload, but it will be empty and no processed metrics should be returned.
        let result = encoder.finish();
        assert!(result.is_ok());

        let (payload, processed) = result.unwrap();
        assert_eq!(payload.uncompressed_byte_size, 0);
        assert_eq!(
            payload.into_payload(),
            get_compressed_empty_sketches_payload()
        );
        assert_eq!(processed.len(), 0);
    }

    #[test]
    fn encode_sketches_breaks_out_when_limit_reached_compressed() {
        // We manually create the encoder with an arbitrarily low "compressed" limit but high
        // "uncompressed" limit to exercise the codepath that should avoid encoding a metric when the
        // compressed payload would exceed the limit.
        let uncompressed_limit = 128;
        let compressed_limit = 32;
        let mut encoder = DatadogMetricsEncoder::with_payload_limits(
            DatadogMetricsEndpoint::Sketches,
            None,
            uncompressed_limit,
            compressed_limit,
        );

        // Trying to encode a metric that would cause us to exceed our compressed limits will
        // _not_ return an error from `try_encode`, but instead will simply return back the metric
        // as it could not be added.
        let sketch = get_simple_sketch();
        let result = encoder.try_encode(sketch.clone());
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), Some(sketch));

        // And similarly, since we didn't actually encode a metric, we _should_ be able to finish
        // this payload, but it will be empty and no processed metrics should be returned.
        let result = encoder.finish();
        assert!(result.is_ok());

        let (payload, processed) = result.unwrap();
        assert_eq!(payload.uncompressed_byte_size, 0);
        assert_eq!(
            payload.into_payload(),
            get_compressed_empty_sketches_payload()
        );
        assert_eq!(processed.len(), 0);
    }

    #[test]
    fn encode_series_v2_breaks_out_when_limit_reached_compressed() {
        // We manually create the encoder with an arbitrarily low "compressed" limit but high
        // "uncompressed" limit to exercise the codepath that should avoid encoding a metric when the
        // compressed payload would exceed the limit.
        let uncompressed_limit = 128;
        let compressed_limit = 32;
        let mut encoder = DatadogMetricsEncoder::with_payload_limits(
            DatadogMetricsEndpoint::Series(SeriesApiVersion::V2),
            None,
            uncompressed_limit,
            compressed_limit,
        );

        // Trying to encode a metric that would cause us to exceed our compressed limits will
        // _not_ return an error from `try_encode`, but instead will simply return back the metric
        // as it could not be added.
        let counter = get_simple_counter();
        let result = encoder.try_encode(counter.clone());
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), Some(counter));

        // And similarly, since we didn't actually encode a metric, we _should_ be able to finish
        // this payload, but it will be empty and no processed metrics should be returned.
        let result = encoder.finish();
        assert!(result.is_ok());

        let (payload, processed) = result.unwrap();
        assert_eq!(payload.uncompressed_byte_size, 0);
        assert_eq!(
            payload.into_payload(),
            get_compressed_empty_series_v2_payload()
        );
        assert_eq!(processed.len(), 0);
    }

    #[test]
    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(
        clippy::cast_precision_loss,
        reason = "Preserve the existing numeric conversion and precision until its bounds are audited."
    )]
    fn zstd_v2_payload_never_exceeds_512kb_with_incompressible_data() {
        // End-to-end regression test using the real 512 KB compressed limit.
        //
        // Metric names are generated with a xorshift64 PRNG producing random printable ASCII
        // (6.5 bits of entropy per byte), making them effectively incompressible for zstd.
        // This makes the capacity estimate tight, so the test validates both directions:
        //
        //   Safety   (upper bound): payload ≤ 512 KB.
        //     Without the fix, the encoder ignores zstd's internal 128 KB buffer.  When the
        //     encoder finally stops, finish() flushes that hidden buffer on top of the already
        //     ~511 KB payload → ~639 KB → TooLarge.
        //
        //   Utilization (lower bound): payload > 95% of 512 KB.
        //     With incompressible data, actual_compressed ≈ max_cs(uncompressed), so the
        //     estimate is tight.  The ~2.5% gap comes from: (1) compressible proto framing
        //     (field tags, timestamps, metadata) that zstd compresses better than max_cs
        //     predicts, (2) the max_cs overhead term (~0.4%), and (3) one-metric stopping
        //     granularity (~1%).

        // xorshift64 PRNG: 5000 random printable ASCII chars per metric name (0x21..0x7E,
        // 93 values ≈ 6.5 bits/byte).  Long names ensure the random portion dominates the
        // compressible proto framing, maximizing utilization.
        const PRINTABLE_START: u8 = 0x21;
        const PRINTABLE_END: u8 = 0x7E;
        const PRINTABLE_LEN: u64 = (PRINTABLE_END - PRINTABLE_START + 1) as u64; // 93
        let mut xor_state = 0xdead_beef_cafe_babe_u64;
        let mut next_name = || -> String {
            std::iter::once('m')
                .chain((0..4999).map(|_| {
                    xor_state ^= xor_state << 13;
                    xor_state ^= xor_state >> 7;
                    xor_state ^= xor_state << 17;
                    (PRINTABLE_START + (xor_state % PRINTABLE_LEN) as u8) as char
                }))
                .collect()
        };

        let mut encoder =
            DatadogMetricsEncoder::new(DatadogMetricsEndpoint::Series(SeriesApiVersion::V2), None);

        let mut accepted = 0usize;
        loop {
            let metric = Metric::new(
                next_name(),
                MetricKind::Incremental,
                MetricValue::Counter {
                    value: (accepted + 1) as f64,
                },
            )
            .with_timestamp(Some(ts()));

            match encoder.try_encode(metric) {
                Ok(None) => accepted += 1,
                Ok(Some(_)) => break,
                Err((error, _)) => panic!("unexpected encoding error: {error}"),
            }
        }

        assert!(accepted > 0, "at least one metric must be accepted");

        let compressed_limit = DatadogMetricsEndpoint::Series(SeriesApiVersion::V2)
            .payload_limits()
            .compressed;

        let (payload, _) = encoder.finish().unwrap_or_else(|e| {
            panic!(
                "finish() returned an error after {accepted} metrics — \
                 the capacity estimate failed to prevent overflow: {e:?}"
            )
        });
        let payload_len = payload.into_payload().len();

        // Safety: the hard limit must never be exceeded.
        assert!(
            payload_len <= compressed_limit,
            "payload ({payload_len} bytes) exceeded the {compressed_limit}-byte compressed limit"
        );

        // Utilization: the encoder should use at least 95% of the available capacity.
        let min_utilization = compressed_limit * 95 / 100;
        assert!(
            payload_len > min_utilization,
            "payload ({payload_len} bytes) is below 95% of the {compressed_limit}-byte limit \
             ({min_utilization} bytes) — estimate may be over-conservative"
        );
    }

    #[test]
    fn compressed_limit_is_respected_regardless_of_compressor_internal_buffering() {
        // Regression test for zstd's internal buffering hiding the compressed-size check.
        //
        // zstd buffers up to 128 KB internally before flushing a block to the output Vec.
        // The old capacity check used `get_ref().len()` alone as "compressed bytes so far", which
        // returns 0 until zstd's first 128 KB block completes. This caused the encoder to accept
        // metrics indefinitely — finish() would then return TooLarge, triggering expensive
        // re-encoding.
        //
        // The fix splits the estimate: exact compressed size for flushed blocks, plus
        // max_compressed_size for the unflushed portion (bytes still in zstd's internal buffer).
        // This is accurate for flushed data and bounded for unflushed data.
        //
        // At compressed_limit=512, no zstd block will flush (needs 128 KB of input), so
        // get_ref().len() stays 0 throughout. The old code would accept all 100 metrics;
        // the new code stops after a handful.
        let compressed_limit = 512;
        let mut encoder = DatadogMetricsEncoder::with_payload_limits(
            DatadogMetricsEndpoint::Series(SeriesApiVersion::V2),
            None,
            1_000_000,
            compressed_limit,
        );

        let mut accepted = 0;
        for i in 0..100 {
            let metric = Metric::new(
                format!("counter_{i:0>20}"),
                MetricKind::Incremental,
                MetricValue::Counter {
                    value: f64::from(i + 1),
                },
            )
            .with_timestamp(Some(ts()));
            match encoder.try_encode(metric) {
                Ok(None) => accepted += 1,
                Ok(Some(_)) => break,
                Err((error, _)) => panic!("unexpected encoding error: {error}"),
            }
        }

        assert!(accepted > 0, "encoder should accept at least one metric");
        assert!(
            accepted < 10,
            "encoder accepted too many metrics — compressed limit was likely not enforced (accepted={accepted})"
        );

        let result = encoder.finish();
        assert!(
            result.is_ok(),
            "finish() must not return TooLarge: {:?}",
            result.err()
        );
        let (payload, _) = result.unwrap();
        assert!(
            payload.into_payload().len() <= compressed_limit,
            "payload exceeded compressed_limit"
        );
    }

    #[test]
    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(
        clippy::cast_precision_loss,
        reason = "Preserve the existing numeric conversion and precision until its bounds are audited."
    )]
    fn zstd_buffered_bound_resets_to_last_metric_size_after_block_flush() {
        // White-box test: directly verifies that buffered_bound resets to exactly n (the last
        // metric's encoded size) when a zstd block flush occurs, not to 0 or some other value.
        //
        // buffered_bound is an upper bound on bytes in zstd's internal buffer.  On each write it
        // accumulates (+= n).  When a flush is detected (get_ref().len() grows), it resets to n —
        // meaning only the triggering write could straddle the block boundary.
        //
        // If it reset to 0 instead, subsequent capacity checks would degenerate to
        //   flushed_compressed + max_cs(n)
        // which vastly underestimates for any data written after the flush, re-introducing the
        // original blind spot.  If it failed to reset at all, the encoder would become
        // over-conservative and reject valid metrics after the first flush.
        //
        // Strategy:
        //   1. Measure a single metric's encoded size by inspecting buffered_bound after one write.
        //   2. Feed metrics into a second encoder (with unlimited limits) until buffered_bound
        //      *decreases*, which signals a block flush.  Assert the post-flush value equals
        //      exactly one metric's encoded size.

        let make_metric = |i: usize| {
            // Fixed-width name (600-char zero-padded) gives a constant per-metric encoded size.
            // Value is (i + 1) to ensure it is never 0.0: proto3 omits default (zero) values,
            // which would make the first metric smaller than the rest.
            Metric::new(
                format!("counter_{i:0>600}"),
                MetricKind::Incremental,
                MetricValue::Counter {
                    value: (i + 1) as f64,
                },
            )
            .with_timestamp(Some(ts()))
        };

        // Step 1: measure a single metric's encoded size.
        let metric_size = {
            let mut probe = DatadogMetricsEncoder::with_payload_limits(
                DatadogMetricsEndpoint::Series(SeriesApiVersion::V2),
                None,
                usize::MAX,
                usize::MAX,
            );
            assert!(
                probe.try_encode(make_metric(0)).unwrap().is_none(),
                "first metric must be accepted"
            );
            probe.buffered_bound()
        };
        assert!(metric_size > 0, "encoded metric must be non-empty");

        // Step 2: encode metrics until buffered_bound decreases (= flush detected).
        let mut encoder = DatadogMetricsEncoder::with_payload_limits(
            DatadogMetricsEndpoint::Series(SeriesApiVersion::V2),
            None,
            usize::MAX,
            usize::MAX,
        );

        let mut prev_buffered = 0usize;
        let mut flush_seen = false;

        for i in 0..1000 {
            let metric = make_metric(i);
            match encoder.try_encode(metric) {
                Ok(None) => {}
                Ok(Some(_)) => panic!("unexpected rejection at i={i} with unlimited limits"),
                Err((error, _)) => panic!("unexpected error at i={i}: {error}"),
            }

            let curr = encoder.buffered_bound();

            if curr < prev_buffered {
                // A block flush just occurred: buffered_bound must reset to exactly n.
                assert_eq!(
                    curr, metric_size,
                    "after block flush, buffered_bound should reset to one metric's encoded size \
                     ({metric_size} bytes) but got {curr}"
                );
                flush_seen = true;
                break;
            }

            prev_buffered = curr;
        }

        assert!(
            flush_seen,
            "no zstd block flush detected after 1000 metrics — increase loop bound or metric size"
        );
    }

    fn arb_counter_metric() -> impl Strategy<Value = Metric> {
        let name = string_regex("[a-zA-Z][a-zA-Z0-9_]{8,96}").expect("regex should not be invalid");
        let value = ARB_POSITIVE_F64;
        let tags = btree_map(
            any::<u64>().prop_map(|v| v.to_string()),
            any::<u64>().prop_map(|v| v.to_string()),
            0..64,
        )
        .prop_map(|tags| (!tags.is_empty()).then(|| MetricTags::from(tags)));

        (name, value, tags).prop_map(|(metric_name, metric_value, metric_tags)| {
            let metric_value = MetricValue::Counter {
                value: metric_value,
            };
            Metric::new(metric_name, MetricKind::Incremental, metric_value).with_tags(metric_tags)
        })
    }

    proptest! {
        #[test]
        fn encoding_check_for_payload_limit_edge_cases_v2(
            uncompressed_limit in 1..10_000_000usize,
            compressed_limit in 1..1_000_000usize,
            metric in arb_counter_metric(),
        ) {
            let mut encoder = DatadogMetricsEncoder::with_payload_limits(
                DatadogMetricsEndpoint::Series(SeriesApiVersion::V2),
                None,
                uncompressed_limit,
                compressed_limit,
            );
            _ = encoder.try_encode(metric);

            if let Ok((payload, _processed)) = encoder.finish() {
                let payload = payload.into_payload();
                prop_assert!(payload.len() <= compressed_limit);

                // V2 uses zstd.
                let result = CappedDecoder::zstd(&payload[..])
                    .and_then(vector_common::decompression::CappedDecoder::decompress)
                    .map(Bytes::from);
                prop_assert!(result.is_ok());

                let decompressed = result.unwrap();
                prop_assert!(decompressed.len() <= uncompressed_limit);
            }
        }
    }
}
