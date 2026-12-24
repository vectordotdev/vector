use chrono::{TimeZone, Utc};
use vector_core::event::{
    Event, Metric as MetricEvent, MetricKind, MetricTags, MetricValue,
    metric::{Bucket, Quantile, TagValue},
};

use super::common::tag_set_to_any_value;
use super::proto::{
    collector::metrics::v1::ExportMetricsServiceRequest,
    common::v1::{AnyValue, InstrumentationScope, KeyValue},
    metrics::v1::{
        AggregationTemporality, ExponentialHistogram, ExponentialHistogramDataPoint, Gauge,
        Histogram, HistogramDataPoint, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, Sum,
        Summary, SummaryDataPoint, metric::Data, number_data_point::Value as NumberDataPointValue,
        summary_data_point::ValueAtQuantile,
    },
    resource::v1::Resource,
};

// Tag key for the scalar `InstrumentationScope::name` field.
const SCOPE_NAME_KEY: &str = "scope.name";
// Tag key for the scalar `InstrumentationScope::version` field.
const SCOPE_VERSION_KEY: &str = "scope.version";
// Prefix routing a tag into the resource attribute set.
const RESOURCE_PREFIX: &str = "resource.";
// Prefix routing a tag into the scope attribute set.
const SCOPE_PREFIX: &str = "scope.";

/// OTLP `DataPointFlags.DATA_POINT_FLAGS_NO_RECORDED_VALUE_MASK`. Written as a literal
/// rather than a cast of the generated enum, whose discriminant is `i32` and would trip
/// `clippy::cast_sign_loss`; `no_recorded_value_mask_matches_proto` pins the two together.
const NO_RECORDED_VALUE_MASK: u32 = 1;

/// The NaN payload Prometheus remote-write 1.0 requires for a staleness marker.
pub const PROMETHEUS_STALE_NAN: f64 = f64::from_bits(0x7ff0_0000_0000_0002);

/// Masked rather than compared, so the proto's reserved bits 2-31 are ignored.
const fn has_no_recorded_value(flags: u32) -> bool {
    flags & NO_RECORDED_VALUE_MASK == NO_RECORDED_VALUE_MASK
}

/// Decode rule for a scalar: `NO_RECORDED_VALUE` wins over whatever the point carries.
///
/// Only cumulative (Absolute) points emit the Prometheus staleness marker. A flagged
/// **delta** point means "no observation this interval" and decodes to `0.0`, which is a
/// no-op when added to a running total in `MetricSet::incremental_to_absolute`. Emitting
/// `NaN` for a delta would corrupt the cached running total and poison every subsequent
/// valid sample for that series.
fn value_or_stale(flags: u32, kind: MetricKind, value: f64) -> f64 {
    if has_no_recorded_value(flags) && kind == MetricKind::Absolute {
        PROMETHEUS_STALE_NAN
    } else {
        value
    }
}

/// Decode rule for an optional histogram sum. `Some` is what makes a `prometheus_remote_write`
/// sink emit the `_sum` staleness marker, so a cumulative flagged point returns `Some(NaN)`.
/// A flagged delta returns `None` for the same reason as `value_or_stale`: adding `NaN` to the
/// running sum would corrupt all future samples.
fn sum_or_stale(flags: u32, kind: MetricKind, sum: Option<f64>) -> Option<f64> {
    if has_no_recorded_value(flags) && kind == MetricKind::Absolute {
        Some(PROMETHEUS_STALE_NAN)
    } else {
        sum
    }
}

/// OTLP represents an absent measurement as a zero paired with `NO_RECORDED_VALUE`.
fn no_recorded_value_if_nan(value: f64) -> (f64, u32) {
    if value.is_nan() {
        (0.0, NO_RECORDED_VALUE_MASK)
    } else {
        (value, 0)
    }
}

impl ResourceMetrics {
    pub fn into_event_iter(self) -> impl Iterator<Item = Event> {
        let resource = self.resource;

        self.scope_metrics
            .into_iter()
            .flat_map(move |scope_metrics| {
                let scope = scope_metrics.scope;
                let resource = resource.clone();

                scope_metrics.metrics.into_iter().flat_map(move |metric| {
                    let metric_name = metric.name;
                    match metric.data {
                        Some(Data::Gauge(g)) => {
                            Self::convert_gauge(g, resource.as_ref(), scope.as_ref(), metric_name)
                        }
                        Some(Data::Sum(s)) => {
                            Self::convert_sum(s, resource.as_ref(), scope.as_ref(), metric_name)
                        }
                        Some(Data::Histogram(h)) => Self::convert_histogram(
                            h,
                            resource.as_ref(),
                            scope.as_ref(),
                            metric_name,
                        ),
                        Some(Data::ExponentialHistogram(e)) => Self::convert_exp_histogram(
                            e,
                            resource.as_ref(),
                            scope.as_ref(),
                            metric_name,
                        ),
                        Some(Data::Summary(su)) => Self::convert_summary(
                            su,
                            resource.as_ref(),
                            scope.as_ref(),
                            metric_name,
                        ),
                        _ => Vec::new(),
                    }
                })
            })
    }

    fn convert_gauge(
        gauge: Gauge,
        resource: Option<&Resource>,
        scope: Option<&InstrumentationScope>,
        metric_name: String,
    ) -> Vec<Event> {
        gauge
            .data_points
            .into_iter()
            .map(move |point| {
                GaugeMetric {
                    resource: resource.cloned(),
                    scope: scope.cloned(),
                    point,
                }
                .into_metric(metric_name.clone())
            })
            .collect()
    }

    fn convert_sum(
        sum: Sum,
        resource: Option<&Resource>,
        scope: Option<&InstrumentationScope>,
        metric_name: String,
    ) -> Vec<Event> {
        sum.data_points
            .into_iter()
            .map(move |point| {
                SumMetric {
                    aggregation_temporality: sum.aggregation_temporality,
                    resource: resource.cloned(),
                    scope: scope.cloned(),
                    is_monotonic: sum.is_monotonic,
                    point,
                }
                .into_metric(metric_name.clone())
            })
            .collect()
    }

    fn convert_histogram(
        histogram: Histogram,
        resource: Option<&Resource>,
        scope: Option<&InstrumentationScope>,
        metric_name: String,
    ) -> Vec<Event> {
        histogram
            .data_points
            .into_iter()
            .map(move |point| {
                HistogramMetric {
                    aggregation_temporality: histogram.aggregation_temporality,
                    resource: resource.cloned(),
                    scope: scope.cloned(),
                    point,
                }
                .into_metric(metric_name.clone())
            })
            .collect()
    }

    fn convert_exp_histogram(
        histogram: ExponentialHistogram,
        resource: Option<&Resource>,
        scope: Option<&InstrumentationScope>,
        metric_name: String,
    ) -> Vec<Event> {
        histogram
            .data_points
            .into_iter()
            .map(move |point| {
                ExpHistogramMetric {
                    aggregation_temporality: histogram.aggregation_temporality,
                    resource: resource.cloned(),
                    scope: scope.cloned(),
                    point,
                }
                .into_metric(metric_name.clone())
            })
            .collect()
    }

    fn convert_summary(
        summary: Summary,
        resource: Option<&Resource>,
        scope: Option<&InstrumentationScope>,
        metric_name: String,
    ) -> Vec<Event> {
        summary
            .data_points
            .into_iter()
            .map(move |point| {
                SummaryMetric {
                    resource: resource.cloned(),
                    scope: scope.cloned(),
                    point,
                }
                .into_metric(metric_name.clone())
            })
            .collect()
    }
}

struct GaugeMetric {
    resource: Option<Resource>,
    scope: Option<InstrumentationScope>,
    point: NumberDataPoint,
}

struct SumMetric {
    aggregation_temporality: i32,
    resource: Option<Resource>,
    scope: Option<InstrumentationScope>,
    point: NumberDataPoint,
    is_monotonic: bool,
}

struct SummaryMetric {
    resource: Option<Resource>,
    scope: Option<InstrumentationScope>,
    point: SummaryDataPoint,
}

struct HistogramMetric {
    aggregation_temporality: i32,
    resource: Option<Resource>,
    scope: Option<InstrumentationScope>,
    point: HistogramDataPoint,
}

struct ExpHistogramMetric {
    aggregation_temporality: i32,
    resource: Option<Resource>,
    scope: Option<InstrumentationScope>,
    point: ExponentialHistogramDataPoint,
}

#[must_use]
pub fn build_metric_tags(
    resource: Option<Resource>,
    scope: Option<InstrumentationScope>,
    attributes: Vec<KeyValue>,
) -> MetricTags {
    let mut tags = MetricTags::default();

    if let Some(res) = resource {
        for attr in res.attributes {
            if let Some(pb_value) = attr.value.and_then(|value| value.value) {
                tags.insert(format!("resource.{}", attr.key), TagValue::from(pb_value));
            }
        }
    }

    if let Some(scope) = scope {
        if !scope.name.is_empty() {
            tags.insert("scope.name".to_string(), scope.name);
        }
        if !scope.version.is_empty() {
            tags.insert("scope.version".to_string(), scope.version);
        }
        for attr in scope.attributes {
            if let Some(pb_value) = attr.value.and_then(|value| value.value) {
                tags.insert(format!("scope.{}", attr.key), TagValue::from(pb_value));
            }
        }
    }

    for attr in attributes {
        if let Some(pb_value) = attr.value.and_then(|value| value.value) {
            tags.insert(attr.key, TagValue::from(pb_value));
        }
    }

    tags
}

impl SumMetric {
    fn into_metric(self, metric_name: String) -> Event {
        // https://github.com/vectordotdev/vector/issues/23659
        #[allow(
            clippy::cast_possible_wrap,
            reason = "preserve existing unsigned OTLP timestamp conversion; out-of-range handling is deferred"
        )]
        let timestamp = Some(Utc.timestamp_nanos(self.point.time_unix_nano as i64));
        let kind = if self.aggregation_temporality == AggregationTemporality::Delta as i32 {
            MetricKind::Incremental
        } else {
            MetricKind::Absolute
        };
        let value = value_or_stale(
            self.point.flags,
            kind,
            self.point.value.to_f64().unwrap_or(0.0),
        );
        let attributes = build_metric_tags(self.resource, self.scope, self.point.attributes);

        // as per otel doc non_monotonic sum would be better transformed to gauge in time-series
        let metric_value = if self.is_monotonic {
            MetricValue::Counter { value }
        } else {
            MetricValue::Gauge { value }
        };

        MetricEvent::new(metric_name, kind, metric_value)
            .with_tags(Some(attributes))
            .with_timestamp(timestamp)
            .into()
    }
}

impl GaugeMetric {
    fn into_metric(self, metric_name: String) -> Event {
        // https://github.com/vectordotdev/vector/issues/23659
        #[allow(
            clippy::cast_possible_wrap,
            reason = "preserve existing unsigned OTLP timestamp conversion; out-of-range handling is deferred"
        )]
        let timestamp = Some(Utc.timestamp_nanos(self.point.time_unix_nano as i64));
        // OTLP's Gauge message has no aggregation temporality: every point is a point-in-time
        // measurement, decoded as Absolute, so a flagged point always carries the marker.
        let value = value_or_stale(
            self.point.flags,
            MetricKind::Absolute,
            self.point.value.to_f64().unwrap_or(0.0),
        );
        let attributes = build_metric_tags(self.resource, self.scope, self.point.attributes);

        MetricEvent::new(
            metric_name,
            MetricKind::Absolute,
            MetricValue::Gauge { value },
        )
        .with_timestamp(timestamp)
        .with_tags(Some(attributes))
        .into()
    }
}

impl HistogramMetric {
    fn into_metric(self, metric_name: String) -> Event {
        // https://github.com/vectordotdev/vector/issues/23659
        #[allow(
            clippy::cast_possible_wrap,
            reason = "preserve existing unsigned OTLP timestamp conversion; out-of-range handling is deferred"
        )]
        let timestamp = Some(Utc.timestamp_nanos(self.point.time_unix_nano as i64));
        let attributes = build_metric_tags(self.resource, self.scope, self.point.attributes);
        let buckets = match self.point.bucket_counts.len() {
            0 => Vec::new(),
            n => {
                let mut buckets = Vec::with_capacity(n);

                for (i, &count) in self.point.bucket_counts.iter().enumerate() {
                    // there are n+1 buckets, since we have -Inf, +Inf on the sides
                    let upper_limit = self
                        .point
                        .explicit_bounds
                        .get(i)
                        .copied()
                        .unwrap_or(f64::INFINITY);
                    buckets.push(Bucket { count, upper_limit });
                }

                buckets
            }
        };

        let kind = if self.aggregation_temporality == AggregationTemporality::Delta as i32 {
            MetricKind::Incremental
        } else {
            MetricKind::Absolute
        };

        let sum = sum_or_stale(self.point.flags, kind, self.point.sum);

        MetricEvent::new(
            metric_name,
            kind,
            MetricValue::AggregatedHistogram {
                buckets,
                count: self.point.count,
                sum,
            },
        )
        .with_timestamp(timestamp)
        .with_tags(Some(attributes))
        .into()
    }
}

impl ExpHistogramMetric {
    fn into_metric(self, metric_name: String) -> Event {
        // we have to convert Exponential Histogram to agg histogram using scale and base
        // https://github.com/vectordotdev/vector/issues/23659
        #[allow(
            clippy::cast_possible_wrap,
            reason = "preserve existing unsigned OTLP timestamp conversion; out-of-range handling is deferred"
        )]
        let timestamp = Some(Utc.timestamp_nanos(self.point.time_unix_nano as i64));
        let attributes = build_metric_tags(self.resource, self.scope, self.point.attributes);

        let scale = self.point.scale;
        // from Opentelemetry docs: base = 2**(2**(-scale))
        let base = 2f64.powf(2f64.powi(-scale));

        let mut buckets = Vec::new();

        if let Some(negative_buckets) = self.point.negative {
            // A higher index holds more negative values, so the buckets go in reverse to keep the
            // upper limits increasing.
            for (i, &count) in negative_buckets.bucket_counts.iter().enumerate().rev() {
                // https://github.com/vectordotdev/vector/issues/23659
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_possible_wrap,
                    reason = "preserve existing exponential histogram index conversion; overflow handling is deferred"
                )]
                let index = negative_buckets.offset + i as i32;
                let upper_limit = -base.powi(index);
                buckets.push(Bucket { count, upper_limit });
            }
        }

        if self.point.zero_count > 0 {
            buckets.push(Bucket {
                count: self.point.zero_count,
                upper_limit: 0.0,
            });
        }

        if let Some(positive_buckets) = self.point.positive {
            for (i, &count) in positive_buckets.bucket_counts.iter().enumerate() {
                // https://github.com/vectordotdev/vector/issues/23659
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_possible_wrap,
                    reason = "preserve existing exponential histogram index conversion; overflow handling is deferred"
                )]
                let index = positive_buckets.offset + i as i32;
                let upper_limit = base.powi(index + 1);
                buckets.push(Bucket { count, upper_limit });
            }
        }

        let kind = if self.aggregation_temporality == AggregationTemporality::Delta as i32 {
            MetricKind::Incremental
        } else {
            MetricKind::Absolute
        };

        let sum = sum_or_stale(self.point.flags, kind, self.point.sum);

        MetricEvent::new(
            metric_name,
            kind,
            MetricValue::AggregatedHistogram {
                buckets,
                count: self.point.count,
                sum,
            },
        )
        .with_timestamp(timestamp)
        .with_tags(Some(attributes))
        .into()
    }
}

impl SummaryMetric {
    fn into_metric(self, metric_name: String) -> Event {
        // https://github.com/vectordotdev/vector/issues/23659
        #[allow(
            clippy::cast_possible_wrap,
            reason = "preserve existing unsigned OTLP timestamp conversion; out-of-range handling is deferred"
        )]
        let timestamp = Some(Utc.timestamp_nanos(self.point.time_unix_nano as i64));
        let attributes = build_metric_tags(self.resource, self.scope, self.point.attributes);

        // `NO_RECORDED_VALUE` is a whole-point signal, so the quantile values go stale with the
        // sum. Leaving them at 0.0 would make a `prometheus_remote_write` sink publish
        // `foo{quantile="0.5"} 0`, a fabricated observation. OTLP's Summary message has no
        // aggregation temporality (always decoded as Absolute), so the marker is always safe
        // here: there is no running total for it to poison.
        let flags = self.point.flags;
        let quantiles: Vec<Quantile> = self
            .point
            .quantile_values
            .iter()
            .map(|q| Quantile {
                quantile: q.quantile,
                value: value_or_stale(flags, MetricKind::Absolute, q.value),
            })
            .collect();
        let sum = value_or_stale(flags, MetricKind::Absolute, self.point.sum);

        MetricEvent::new(
            metric_name,
            MetricKind::Absolute,
            MetricValue::AggregatedSummary {
                quantiles,
                count: self.point.count,
                sum,
            },
        )
        .with_timestamp(timestamp)
        .with_tags(Some(attributes))
        .into()
    }
}

pub trait ToF64 {
    fn to_f64(self) -> Option<f64>;
}

impl ToF64 for Option<NumberDataPointValue> {
    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(
        clippy::cast_precision_loss,
        reason = "Vector numeric metrics use f64; preserve the existing integer conversion"
    )]
    fn to_f64(self) -> Option<f64> {
        match self {
            Some(NumberDataPointValue::AsDouble(f)) => Some(f),
            Some(NumberDataPointValue::AsInt(i)) => Some(i as f64),
            None => None,
        }
    }
}

fn push_key_value(attributes: &mut Vec<KeyValue>, key: String, value: AnyValue) {
    if key.trim().is_empty() {
        return;
    }
    attributes.push(KeyValue {
        key,
        value: Some(value),
    });
}

#[must_use]
pub fn split_metric_tags(tags: MetricTags) -> (Resource, InstrumentationScope, Vec<KeyValue>) {
    let mut resource_attributes = Vec::new();
    let mut scope_name = String::new();
    let mut scope_version = String::new();
    let mut scope_attributes = Vec::new();
    let mut attributes = Vec::new();

    for (mut key, tag_set) in tags.into_iter_sets() {
        // `scope.name`/`scope.version` are scalar string fields on `InstrumentationScope`,
        // not attributes, so they collapse to a single representative value.
        if key == SCOPE_NAME_KEY {
            scope_name = tag_set.into_single().unwrap_or_default();
            continue;
        } else if key == SCOPE_VERSION_KEY {
            scope_version = tag_set.into_single().unwrap_or_default();
            continue;
        }

        let Some(value) = tag_set_to_any_value(tag_set) else {
            continue;
        };

        if key.starts_with(RESOURCE_PREFIX) {
            key.drain(..RESOURCE_PREFIX.len());
            push_key_value(&mut resource_attributes, key, value);
        } else if key.starts_with(SCOPE_PREFIX) {
            key.drain(..SCOPE_PREFIX.len());
            push_key_value(&mut scope_attributes, key, value);
        } else {
            push_key_value(&mut attributes, key, value);
        }
    }

    let resource = Resource {
        attributes: resource_attributes,
        dropped_attributes_count: 0,
    };
    let scope = InstrumentationScope {
        name: scope_name,
        version: scope_version,
        attributes: scope_attributes,
        dropped_attributes_count: 0,
    };

    (resource, scope, attributes)
}

fn reject_duplicate_values(
    values: impl Iterator<Item = f64>,
    description: &str,
) -> Result<(), vector_common::Error> {
    let mut previous: Option<f64> = None;
    for value in values {
        if previous == Some(value) {
            return Err(format!(
                "{description} must be strictly increasing, but found duplicate value {value}"
            )
            .into());
        }
        previous = Some(value);
    }
    Ok(())
}

/// Callers must strip staleness NaNs before calling this. The NaN guard is defence in depth:
/// `NaN != 0.0` is `true`, so without the pre-filter a stale summary with `count == 0` would
/// fail with the misleading "sum (NaN) must be zero when count is zero".
fn reject_invalid_sum(
    count: u64,
    sum: f64,
    description: &str,
) -> Result<Option<f64>, vector_common::Error> {
    if sum.is_nan() {
        return Err(format!("{description} sum must not be NaN").into());
    }
    if count == 0 && sum != 0.0 {
        Err(format!("{description} sum ({sum}) must be zero when count is zero").into())
    } else {
        let sum = (sum >= 0.0).then_some(sum);
        Ok(sum)
    }
}

struct OTLPDataConverter {
    kind: MetricKind,
    timestamp_ns: u64,
    start_time_ns: u64,
    attrs: Vec<KeyValue>,
    temporality: i32,
}

impl OTLPDataConverter {
    fn new(kind: MetricKind, timestamp_ns: u64, start_time_ns: u64, attrs: Vec<KeyValue>) -> Self {
        let temporality = match kind {
            MetricKind::Incremental => AggregationTemporality::Delta,
            MetricKind::Absolute => AggregationTemporality::Cumulative,
        } as i32;
        Self {
            kind,
            timestamp_ns,
            start_time_ns,
            attrs,
            temporality,
        }
    }

    fn metric_value_to_data(self, value: MetricValue) -> Result<Data, vector_common::Error> {
        match value {
            MetricValue::Counter { value } => self.counter(value),
            MetricValue::Gauge { value } => Ok(self.gauge(value)),
            MetricValue::AggregatedHistogram {
                buckets,
                count,
                sum,
            } => self.aggregated_histogram(buckets, count, sum),
            MetricValue::AggregatedSummary {
                quantiles,
                count,
                sum,
            } => self.aggregated_summary(quantiles, count, sum),
            MetricValue::Set { .. } => {
                Err("OTLP serializer does not support Set (statsd-style) metric values".into())
            }
            MetricValue::Distribution { .. } => Err(
                "OTLP serializer does not support Distribution (un-aggregated) metric values"
                    .into(),
            ),
            MetricValue::Sketch { .. } => {
                Err("OTLP serializer does not support Sketch (DDSketch) metric values".into())
            }
        }
    }
    fn counter(self, value: f64) -> Result<Data, vector_common::Error> {
        // Substitute BEFORE either sign check. `NaN >= 0.0` is false, so an Incremental NaN
        // would otherwise get `is_monotonic: false` and decode back as a Gauge, silently
        // changing the metric's type. With the zero substituted first, `0.0 >= 0.0` holds and
        // counter identity survives the round trip. A genuinely negative Absolute counter
        // still errors below.
        let (value, flags) = no_recorded_value_if_nan(value);
        match self.kind {
            MetricKind::Absolute => {
                if value < 0.0 {
                    Err("absolute counter value cannot be negative".into())
                } else {
                    Ok(Data::Sum(Sum {
                        data_points: vec![NumberDataPoint {
                            attributes: self.attrs,
                            start_time_unix_nano: self.start_time_ns,
                            time_unix_nano: self.timestamp_ns,
                            value: Some(NumberDataPointValue::AsDouble(value)),
                            exemplars: Vec::new(),
                            flags,
                        }],
                        aggregation_temporality: self.temporality,
                        is_monotonic: true,
                    }))
                }
            }
            MetricKind::Incremental => Ok(Data::Sum(Sum {
                data_points: vec![NumberDataPoint {
                    attributes: self.attrs,
                    start_time_unix_nano: self.start_time_ns,
                    time_unix_nano: self.timestamp_ns,
                    value: Some(NumberDataPointValue::AsDouble(value)),
                    exemplars: Vec::new(),
                    flags,
                }],
                aggregation_temporality: self.temporality,
                is_monotonic: value >= 0.0,
            })),
        }
    }

    fn gauge(self, value: f64) -> Data {
        let (value, flags) = no_recorded_value_if_nan(value);
        match self.kind {
            MetricKind::Absolute => Data::Gauge(Gauge {
                data_points: vec![NumberDataPoint {
                    attributes: self.attrs,
                    start_time_unix_nano: 0,
                    time_unix_nano: self.timestamp_ns,
                    value: Some(NumberDataPointValue::AsDouble(value)),
                    exemplars: Vec::new(),
                    flags,
                }],
            }),
            MetricKind::Incremental => Data::Sum(Sum {
                data_points: vec![NumberDataPoint {
                    attributes: self.attrs,
                    start_time_unix_nano: self.start_time_ns,
                    time_unix_nano: self.timestamp_ns,
                    value: Some(NumberDataPointValue::AsDouble(value)),
                    exemplars: Vec::new(),
                    flags,
                }],
                aggregation_temporality: self.temporality,
                is_monotonic: false,
            }),
        }
    }

    fn aggregated_histogram(
        self,
        mut buckets: Vec<Bucket>,
        count: u64,
        sum: Option<f64>,
    ) -> Result<Data, vector_common::Error> {
        if let Some(bucket) = buckets.iter().find(|bucket| bucket.upper_limit.is_nan()) {
            return Err(format!(
                "histogram bucket upper_limit must not be NaN, got {}",
                bucket.upper_limit
            )
            .into());
        }

        buckets.sort_by(|a, b| a.upper_limit.total_cmp(&b.upper_limit));

        reject_duplicate_values(
            buckets.iter().map(|bucket| bucket.upper_limit),
            "histogram bucket upper_limit",
        )?;

        // Strip staleness NaN before `reject_invalid_sum`. A histogram with a NaN sum and no
        // observations is flagged `NO_RECORDED_VALUE`; one with real bucket counts omits the
        // sum (NaN carried by omission), because flagging would tell the consumer to discard
        // real observations.
        let stale_sum = sum.is_some_and(f64::is_nan);
        let sum = if stale_sum { None } else { sum };
        let flags = if stale_sum && count == 0 {
            NO_RECORDED_VALUE_MASK
        } else {
            0
        };

        // A histogram that reported no sum has nothing to validate and nothing to encode: OTLP's
        // `sum` is optional for exactly this case, so the absence carries straight through.
        let sum = sum
            .map(|sum| reject_invalid_sum(count, sum, "histogram"))
            .transpose()?
            .flatten();

        // A bucket with a negative upper bound and a nonzero count proves at least one
        // negative event was recorded, even if the aggregate sum is non-negative. OTLP
        // requires sum to be omitted in that case (metrics.proto: sum should only be
        // filled out when measuring non-negative events).
        let has_negative_bucket = buckets
            .iter()
            .any(|bucket| bucket.upper_limit < 0.0 && bucket.count > 0);
        let sum = if has_negative_bucket { None } else { sum };

        let mut bucket_counts: Vec<u64> = buckets.iter().map(|bucket| bucket.count).collect();
        let has_inf_bucket = buckets
            .last()
            .is_some_and(|bucket| bucket.upper_limit == f64::INFINITY);

        let explicit_bounds: Vec<f64> = if has_inf_bucket {
            buckets
                .iter()
                .take(buckets.len() - 1)
                .map(|bucket| bucket.upper_limit)
                .collect()
        } else {
            let bounds = buckets.iter().map(|bucket| bucket.upper_limit).collect();
            let observed: u64 = bucket_counts.iter().sum();
            bucket_counts.push(count.saturating_sub(observed));
            bounds
        };

        let bucket_counts_sum: u64 = bucket_counts.iter().sum();
        if bucket_counts_sum != count {
            return Err(format!(
                "histogram bucket_counts sum ({bucket_counts_sum}) does not equal count ({count})"
            )
            .into());
        }

        Ok(Data::Histogram(Histogram {
            data_points: vec![HistogramDataPoint {
                attributes: self.attrs,
                start_time_unix_nano: self.start_time_ns,
                time_unix_nano: self.timestamp_ns,
                count,
                sum,
                bucket_counts,
                explicit_bounds,
                exemplars: Vec::new(),
                flags,
                min: None,
                max: None,
            }],
            aggregation_temporality: self.temporality,
        }))
    }

    fn aggregated_summary(
        self,
        mut quantiles: Vec<Quantile>,
        count: u64,
        sum: f64,
    ) -> Result<Data, vector_common::Error> {
        if matches!(self.kind, MetricKind::Incremental) {
            return Err("OTLP serializer does not support Delta summary metric values".into());
        }

        if let Some(quantile) = quantiles
            .iter()
            .find(|q| !(0.0..=1.0).contains(&q.quantile))
        {
            return Err(format!(
                "summary quantile {} is outside the valid range [0.0, 1.0]",
                quantile.quantile
            )
            .into());
        }
        // A NaN anywhere in the point widens to the whole point: OTLP's summary `sum` and
        // `ValueAtQuantile.value` are both non-optional, so unlike the histogram's sum a
        // staleness NaN cannot be carried by omission, and OTLP cannot say "this one quantile
        // is stale". The decoder mirrors this by staling the sum and every quantile value.
        let mut stale = sum.is_nan();
        let sum = if stale { 0.0 } else { sum };
        for quantile in &mut quantiles {
            if quantile.value.is_nan() {
                stale = true;
                quantile.value = 0.0;
            } else if quantile.value < 0.0 {
                return Err(format!(
                    "summary quantile value {} must not be negative",
                    quantile.value
                )
                .into());
            }
        }
        let flags = if stale { NO_RECORDED_VALUE_MASK } else { 0 };
        quantiles.sort_by(|a, b| a.quantile.total_cmp(&b.quantile));

        reject_duplicate_values(
            quantiles.iter().map(|quantile| quantile.quantile),
            "summary quantile",
        )?;

        let sum =
            reject_invalid_sum(count, sum, "summary")?.ok_or_else(|| -> vector_common::Error {
                "summary sum must not be negative; the OTLP summary sum field cannot be omitted"
                    .into()
            })?;

        let quantile_values = quantiles
            .into_iter()
            .map(|quantile| ValueAtQuantile {
                quantile: quantile.quantile,
                value: quantile.value,
            })
            .collect();

        Ok(Data::Summary(Summary {
            data_points: vec![SummaryDataPoint {
                attributes: self.attrs,
                start_time_unix_nano: 0,
                time_unix_nano: self.timestamp_ns,
                count,
                sum,
                quantile_values,
                flags,
            }],
        }))
    }
}
fn metric_value_to_data(
    value: MetricValue,
    kind: MetricKind,
    timestamp_ns: u64,
    start_time_ns: u64,
    attrs: Vec<KeyValue>,
) -> Result<Data, vector_common::Error> {
    OTLPDataConverter::new(kind, timestamp_ns, start_time_ns, attrs).metric_value_to_data(value)
}

/// Convert a Vector metric into an OTLP export request.
///
/// # Errors
///
/// Returns an error for unrepresentable timestamps, unsupported metric kinds,
/// or values that cannot be encoded as valid OTLP metrics.
pub fn metric_event_to_export_request(
    metric: MetricEvent,
) -> Result<ExportMetricsServiceRequest, vector_common::Error> {
    let (series, data, _metadata) = metric.into_parts();
    let (time, kind, value) = data.into_parts();
    let tags = series.tags;
    let namespace = series.name.namespace;
    let name = series.name.name;

    let (start_time_ns, timestamp_ns): (u64, u64) = match time.timestamp {
        Some(timestamp) => {
            let timestamp_nanos = timestamp.timestamp_nanos_opt().ok_or_else(|| -> vector_common::Error {
	            format!("metric timestamp {timestamp} is outside the range representable as an OTLP nanosecond timestamp").into()
	        })?;
            let timestamp_ns = u64::try_from(timestamp_nanos).map_err(|_| -> vector_common::Error {
	            format!("metric timestamp {timestamp_nanos} is before the Unix epoch and cannot be encoded as an OTLP nanosecond timestamp").into()
	        })?;

            match (kind, time.interval_ms) {
                (MetricKind::Incremental, Some(interval)) => (
                    timestamp_ns,
                    timestamp_ns.saturating_add(u64::from(interval.get()) * 1_000_000),
                ),
                _ => (0, timestamp_ns),
            }
        }
        None => (0, 0),
    };

    let (resource, scope, attributes) = split_metric_tags(tags.unwrap_or_default());

    let name = match namespace {
        Some(namespace) => format!("{namespace}.{name}"),
        None => name,
    };
    let data = metric_value_to_data(value, kind, timestamp_ns, start_time_ns, attributes)?;

    Ok(ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            resource: Some(resource),
            scope_metrics: vec![ScopeMetrics {
                scope: Some(scope),
                metrics: vec![Metric {
                    name,
                    description: String::new(),
                    unit: String::new(),
                    metadata: vec![],
                    data: Some(data),
                }],
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }],
    })
}

#[cfg(test)]
mod tests {
    use super::super::common::str_to_key_value;
    use super::*;
    use vector_core::event::MetricValue;

    fn encode_data(metric: &MetricEvent) -> Data {
        metric_value_to_data(metric.value().clone(), metric.kind(), 1_000, 0, Vec::new())
            .expect("metric should encode")
    }

    fn number_data_point(data: Data) -> NumberDataPoint {
        match data {
            Data::Sum(sum) => sum.data_points.into_iter().next().unwrap(),
            Data::Gauge(gauge) => gauge.data_points.into_iter().next().unwrap(),
            other => panic!("expected a number data point, got {other:?}"),
        }
    }

    #[test]
    fn counter_to_otlp_sum() {
        let metric = MetricEvent::new(
            "requests",
            MetricKind::Incremental,
            MetricValue::Counter { value: 42.0 },
        )
        .with_timestamp(Some(Utc.timestamp_nanos(1_000)));

        let data =
            metric_value_to_data(metric.value().clone(), metric.kind(), 1_000, 0, Vec::new())
                .expect("counter should encode");

        match data {
            Data::Sum(sum) => {
                assert_eq!(
                    sum.aggregation_temporality,
                    AggregationTemporality::Delta as i32
                );
                let point = sum.data_points.into_iter().next().unwrap();
                assert_eq!(point.value, Some(NumberDataPointValue::AsDouble(42.0)));
                assert_eq!(point.time_unix_nano, 1_000);
            }
            other => panic!("expected Data::Sum, got {other:?}"),
        }

        // Absolute kind maps to Cumulative temporality.
        let metric = MetricEvent::new(
            "requests",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        );
        let data =
            metric_value_to_data(metric.value().clone(), metric.kind(), 1, 0, Vec::new()).unwrap();
        match data {
            Data::Sum(sum) => assert_eq!(
                sum.aggregation_temporality,
                AggregationTemporality::Cumulative as i32
            ),
            other => panic!("expected Data::Sum, got {other:?}"),
        }
    }

    #[test]
    fn incremental_interval_sets_delta_start_time() {
        use std::num::NonZeroU32;

        let time_ns = 1_000_000_000; // 1s
        let interval_ns = 10_000_000; // 10ms

        let sum_point = |metric: MetricEvent| {
            let request = metric_event_to_export_request(metric).expect("counter should encode");
            match request.resource_metrics[0].scope_metrics[0].metrics[0]
                .data
                .clone()
                .unwrap()
            {
                Data::Sum(sum) => sum.data_points.into_iter().next().unwrap(),
                other => panic!("expected Data::Sum, got {other:?}"),
            }
        };

        // Delta (Incremental) with an interval derives the aggregation window end.
        let point = sum_point(
            MetricEvent::new(
                "requests",
                MetricKind::Incremental,
                MetricValue::Counter { value: 1.0 },
            )
            .with_timestamp(Some(Utc.timestamp_nanos(time_ns)))
            .with_interval_ms(NonZeroU32::new(10)),
        );
        assert_eq!(point.start_time_unix_nano, u64::try_from(time_ns).unwrap());
        assert_eq!(
            point.time_unix_nano,
            u64::try_from(time_ns + interval_ns).unwrap()
        );

        // Cumulative (Absolute) must NOT derive a start time even if an interval is present.
        let point = sum_point(
            MetricEvent::new(
                "requests",
                MetricKind::Absolute,
                MetricValue::Counter { value: 1.0 },
            )
            .with_timestamp(Some(Utc.timestamp_nanos(time_ns)))
            .with_interval_ms(NonZeroU32::new(10)),
        );
        assert_eq!(point.start_time_unix_nano, 0);

        // Incremental without an interval leaves the start unset.
        let point = sum_point(
            MetricEvent::new(
                "requests",
                MetricKind::Incremental,
                MetricValue::Counter { value: 1.0 },
            )
            .with_timestamp(Some(Utc.timestamp_nanos(time_ns))),
        );
        assert_eq!(point.start_time_unix_nano, 0);
    }

    #[test]
    fn pre_epoch_timestamp_is_rejected() {
        // A pre-epoch instant yields a negative nanosecond count; it must be rejected rather than
        // wrapping into a far-future unsigned OTLP timestamp.
        let metric = MetricEvent::new(
            "requests",
            MetricKind::Incremental,
            MetricValue::Counter { value: 1.0 },
        )
        .with_timestamp(Some(Utc.timestamp_nanos(-1_000)));

        assert!(metric_event_to_export_request(metric).is_err());
    }

    #[test]
    fn nan_counter_encodes_no_recorded_value() {
        // Incremental: a NaN counter value must flag NO_RECORDED_VALUE on a zero-valued point,
        // and critically must stay monotonic so it decodes back as a Counter, not a Gauge.
        for kind in [MetricKind::Incremental, MetricKind::Absolute] {
            let metric =
                MetricEvent::new("requests", kind, MetricValue::Counter { value: f64::NAN })
                    .with_timestamp(Some(Utc.timestamp_nanos(1_000)));

            let data = encode_data(&metric);
            match data {
                Data::Sum(ref sum) => assert!(sum.is_monotonic),
                other => panic!("expected Data::Sum, got {other:?}"),
            }
            let point = number_data_point(data);
            assert_eq!(point.value, Some(NumberDataPointValue::AsDouble(0.0)));
            assert_eq!(point.flags, NO_RECORDED_VALUE_MASK);
        }
    }

    #[test]
    fn negative_absolute_counter_is_still_rejected() {
        // The NaN substitution must not short-circuit the real negative-value check.
        let metric = MetricEvent::new(
            "requests",
            MetricKind::Absolute,
            MetricValue::Counter { value: -1.0 },
        )
        .with_timestamp(Some(Utc.timestamp_nanos(1_000)));

        assert!(metric_event_to_export_request(metric).is_err());
    }

    #[test]
    fn nan_gauge_encodes_no_recorded_value() {
        // Absolute gauge -> Data::Gauge; Incremental gauge -> non-monotonic Data::Sum.
        // Both must flag NO_RECORDED_VALUE with a zero value.
        let abs_data = encode_data(
            &MetricEvent::new(
                "cpu",
                MetricKind::Absolute,
                MetricValue::Gauge { value: f64::NAN },
            )
            .with_timestamp(Some(Utc.timestamp_nanos(1_000))),
        );
        assert!(matches!(abs_data, Data::Gauge(_)), "expected Data::Gauge");
        let point = number_data_point(abs_data);
        assert_eq!(point.value, Some(NumberDataPointValue::AsDouble(0.0)));
        assert_eq!(point.flags, NO_RECORDED_VALUE_MASK);

        let incr_data = encode_data(
            &MetricEvent::new(
                "cpu",
                MetricKind::Incremental,
                MetricValue::Gauge { value: f64::NAN },
            )
            .with_timestamp(Some(Utc.timestamp_nanos(1_000))),
        );
        match incr_data {
            Data::Sum(ref sum) => assert!(!sum.is_monotonic),
            other => panic!("expected Data::Sum, got {other:?}"),
        }
        let point = number_data_point(incr_data);
        assert_eq!(point.value, Some(NumberDataPointValue::AsDouble(0.0)));
        assert_eq!(point.flags, NO_RECORDED_VALUE_MASK);
    }

    #[test]
    fn nan_histogram_bucket_bound_is_rejected() {
        // A single NaN bound among several otherwise-valid buckets must still be caught.
        let metric = MetricEvent::new(
            "latency",
            MetricKind::Absolute,
            MetricValue::AggregatedHistogram {
                buckets: vec![
                    Bucket {
                        upper_limit: 1.0,
                        count: 1,
                    },
                    Bucket {
                        upper_limit: f64::NAN,
                        count: 1,
                    },
                    Bucket {
                        upper_limit: 5.0,
                        count: 1,
                    },
                    Bucket {
                        upper_limit: f64::INFINITY,
                        count: 1,
                    },
                ],
                count: 4,
                sum: Some(10.0),
            },
        )
        .with_timestamp(Some(Utc.timestamp_nanos(1_000)));

        assert!(metric_event_to_export_request(metric).is_err());
    }

    #[test]
    fn negative_bucket_with_nonzero_count_omits_histogram_sum() {
        // A bucket with a negative upper bound and a nonzero count proves a negative
        // event was recorded, even though the aggregate sum here is positive. OTLP
        // requires sum to be omitted in that case rather than emitted as-is.
        let buckets = vec![
            Bucket {
                upper_limit: -5.0,
                count: 1,
            },
            Bucket {
                upper_limit: 1.0,
                count: 0,
            },
            Bucket {
                upper_limit: f64::INFINITY,
                count: 3,
            },
        ];
        let metric = MetricEvent::new(
            "latency",
            MetricKind::Absolute,
            MetricValue::AggregatedHistogram {
                buckets,
                count: 4,
                sum: Some(10.0),
            },
        );

        let data =
            metric_value_to_data(metric.value().clone(), metric.kind(), 42, 0, Vec::new()).unwrap();
        match data {
            Data::Histogram(histogram) => {
                let point = histogram.data_points.into_iter().next().unwrap();
                assert_eq!(point.sum, None);
            }
            other => panic!("expected Data::Histogram, got {other:?}"),
        }
    }

    #[test]
    fn negative_bucket_with_zero_count_keeps_histogram_sum() {
        // A negative bound with a zero count does not prove any negative event was
        // recorded, so the aggregate sum must still be emitted.
        let buckets = vec![
            Bucket {
                upper_limit: -5.0,
                count: 0,
            },
            Bucket {
                upper_limit: 1.0,
                count: 1,
            },
            Bucket {
                upper_limit: f64::INFINITY,
                count: 3,
            },
        ];
        let metric = MetricEvent::new(
            "latency",
            MetricKind::Absolute,
            MetricValue::AggregatedHistogram {
                buckets,
                count: 4,
                sum: Some(10.0),
            },
        );

        let data =
            metric_value_to_data(metric.value().clone(), metric.kind(), 42, 0, Vec::new()).unwrap();
        match data {
            Data::Histogram(histogram) => {
                let point = histogram.data_points.into_iter().next().unwrap();
                assert_eq!(point.sum, Some(10.0));
            }
            other => panic!("expected Data::Histogram, got {other:?}"),
        }
    }

    #[test]
    fn nan_histogram_sum_with_observations_omits_sum_without_flag() {
        // With real bucket counts, flagging would tell the consumer to discard real
        // observations, so the point must not be flagged; the NaN sum is simply omitted.
        let metric = MetricEvent::new(
            "latency",
            MetricKind::Absolute,
            MetricValue::AggregatedHistogram {
                buckets: vec![
                    Bucket {
                        upper_limit: 1.0,
                        count: 1,
                    },
                    Bucket {
                        upper_limit: 5.0,
                        count: 1,
                    },
                    Bucket {
                        upper_limit: f64::INFINITY,
                        count: 1,
                    },
                ],
                count: 3,
                sum: Some(f64::NAN),
            },
        )
        .with_timestamp(Some(Utc.timestamp_nanos(1_000)));

        let data = encode_data(&metric);
        match data {
            Data::Histogram(histogram) => {
                let point = histogram.data_points.into_iter().next().unwrap();
                assert_eq!(point.sum, None);
                assert_eq!(point.flags, 0);
            }
            other => panic!("expected Data::Histogram, got {other:?}"),
        }
    }

    #[test]
    fn nan_histogram_sum_without_observations_sets_no_recorded_value() {
        // No observations at all: a NaN sum with count == 0 is the staleness marker, and it
        // must flag the whole point.
        let metric = MetricEvent::new(
            "latency",
            MetricKind::Absolute,
            MetricValue::AggregatedHistogram {
                buckets: vec![Bucket {
                    upper_limit: f64::INFINITY,
                    count: 0,
                }],
                count: 0,
                sum: Some(f64::NAN),
            },
        )
        .with_timestamp(Some(Utc.timestamp_nanos(1_000)));

        let data = encode_data(&metric);
        match data {
            Data::Histogram(histogram) => {
                let point = histogram.data_points.into_iter().next().unwrap();
                assert_eq!(point.sum, None);
                assert_eq!(point.flags, NO_RECORDED_VALUE_MASK);
            }
            other => panic!("expected Data::Histogram, got {other:?}"),
        }
    }

    #[test]
    fn nan_summary_sum_encodes_zero_and_no_recorded_value() {
        // A NaN sum flags the whole point and zeroes the sum field, even with valid quantiles.
        let metric = MetricEvent::new(
            "latency",
            MetricKind::Absolute,
            MetricValue::AggregatedSummary {
                quantiles: vec![
                    Quantile {
                        quantile: 0.5,
                        value: 1.0,
                    },
                    Quantile {
                        quantile: 0.9,
                        value: 2.0,
                    },
                    Quantile {
                        quantile: 0.99,
                        value: 3.0,
                    },
                ],
                count: 3,
                sum: f64::NAN,
            },
        )
        .with_timestamp(Some(Utc.timestamp_nanos(1_000)));

        let data = encode_data(&metric);
        match data {
            Data::Summary(summary) => {
                let point = summary.data_points.into_iter().next().unwrap();
                assert_eq!(point.sum.to_bits(), 0.0_f64.to_bits());
                assert_eq!(point.flags, NO_RECORDED_VALUE_MASK);
                // Encode only zeroes the NaN carrier itself; the real quantile values survive
                // on the wire alongside the flag. Decode is where the point widens to fully
                // stale, since a decoder cannot tell which fields were genuinely NaN.
                assert_eq!(
                    point.quantile_values,
                    vec![
                        ValueAtQuantile {
                            quantile: 0.5,
                            value: 1.0
                        },
                        ValueAtQuantile {
                            quantile: 0.9,
                            value: 2.0
                        },
                        ValueAtQuantile {
                            quantile: 0.99,
                            value: 3.0
                        },
                    ]
                );
            }
            other => panic!("expected Data::Summary, got {other:?}"),
        }
    }

    #[test]
    fn negative_summary_sum_is_rejected() {
        // Unlike histogram's optional sum, OTLP summary's sum field cannot be omitted,
        // so a negative sum must be rejected
        let metric = MetricEvent::new(
            "latency",
            MetricKind::Absolute,
            MetricValue::AggregatedSummary {
                quantiles: vec![
                    Quantile {
                        quantile: 0.5,
                        value: 1.0,
                    },
                    Quantile {
                        quantile: 0.9,
                        value: 2.0,
                    },
                    Quantile {
                        quantile: 0.99,
                        value: 3.0,
                    },
                ],
                count: 3,
                sum: -1.0,
            },
        )
        .with_timestamp(Some(Utc.timestamp_nanos(1_000)));

        assert!(metric_event_to_export_request(metric).is_err());
    }

    #[test]
    fn nan_summary_quantile_value_encodes_zero_and_no_recorded_value() {
        // A single NaN quantile value flags the whole point; only the NaN itself is zeroed.
        let metric = MetricEvent::new(
            "latency",
            MetricKind::Absolute,
            MetricValue::AggregatedSummary {
                quantiles: vec![
                    Quantile {
                        quantile: 0.5,
                        value: 1.0,
                    },
                    Quantile {
                        quantile: 0.9,
                        value: f64::NAN,
                    },
                    Quantile {
                        quantile: 0.99,
                        value: 3.0,
                    },
                ],
                count: 3,
                sum: 6.0,
            },
        )
        .with_timestamp(Some(Utc.timestamp_nanos(1_000)));

        let data = encode_data(&metric);
        match data {
            Data::Summary(summary) => {
                let point = summary.data_points.into_iter().next().unwrap();
                assert_eq!(point.flags, NO_RECORDED_VALUE_MASK);
                // Encode zeroes only the NaN carrier; the real sum and quantile values stay on
                // the wire. The decoder is what widens the flagged point to fully stale.
                assert_eq!(point.sum.to_bits(), 6.0_f64.to_bits());
                let values: Vec<f64> = point.quantile_values.iter().map(|q| q.value).collect();
                assert_eq!(values, vec![1.0, 0.0, 3.0]);
            }
            other => panic!("expected Data::Summary, got {other:?}"),
        }
    }

    #[test]
    fn nan_summary_quantile_position_is_rejected() {
        // A NaN quantile *position* is undefined shape, not a missing measurement: OTLP
        // cannot represent it, and this path is unaffected by the staleness handling above.
        // `!(0.0..=1.0).contains(&f64::NAN)` is `true`, so this already errors; pin it.
        let metric = MetricEvent::new(
            "latency",
            MetricKind::Absolute,
            MetricValue::AggregatedSummary {
                quantiles: vec![Quantile {
                    quantile: f64::NAN,
                    value: 1.0,
                }],
                count: 1,
                sum: 1.0,
            },
        )
        .with_timestamp(Some(Utc.timestamp_nanos(1_000)));

        assert!(metric_event_to_export_request(metric).is_err());
    }

    #[test]
    fn no_recorded_value_mask_matches_proto() {
        use super::super::proto::metrics::v1::DataPointFlags;

        // Pins the hand-written literal to the generated enum, so a proto bump is caught.
        assert_eq!(
            i32::try_from(NO_RECORDED_VALUE_MASK).unwrap(),
            DataPointFlags::NoRecordedValueMask as i32
        );
    }

    #[test]
    fn stale_nan_matches_prometheus_bit_pattern() {
        assert!(PROMETHEUS_STALE_NAN.is_nan());
        assert_eq!(PROMETHEUS_STALE_NAN.to_bits(), 0x7ff0_0000_0000_0002);
    }

    fn decoded_metric(event: Event) -> MetricEvent {
        event.into_metric()
    }

    fn stale_number_point(flags: u32, value: f64) -> NumberDataPoint {
        NumberDataPoint {
            value: Some(NumberDataPointValue::AsDouble(value)),
            flags,
            ..Default::default()
        }
    }

    #[test]
    fn no_recorded_value_sum_decodes_to_stale_nan() {
        for is_monotonic in [true, false] {
            let event = SumMetric {
                aggregation_temporality: AggregationTemporality::Cumulative as i32,
                resource: None,
                scope: None,
                is_monotonic,
                point: stale_number_point(NO_RECORDED_VALUE_MASK, 0.0),
            }
            .into_metric("requests".to_string());

            match (is_monotonic, decoded_metric(event).value().clone()) {
                (true, MetricValue::Counter { value }) | (false, MetricValue::Gauge { value }) => {
                    assert_eq!(value.to_bits(), PROMETHEUS_STALE_NAN.to_bits());
                }
                (_, other) => panic!("unexpected metric value {other:?}"),
            }
        }
    }

    #[test]
    fn no_recorded_value_gauge_decodes_to_stale_nan() {
        let event = GaugeMetric {
            resource: None,
            scope: None,
            point: stale_number_point(NO_RECORDED_VALUE_MASK, 0.0),
        }
        .into_metric("cpu".to_string());

        match decoded_metric(event).value() {
            MetricValue::Gauge { value } => {
                assert_eq!(value.to_bits(), PROMETHEUS_STALE_NAN.to_bits());
            }
            other => panic!("expected a gauge, got {other:?}"),
        }
    }

    #[test]
    fn no_recorded_value_flag_wins_over_a_recorded_value() {
        // Per the proto the flag wins, so the carried 7.0 is discarded.
        let event = GaugeMetric {
            resource: None,
            scope: None,
            point: stale_number_point(NO_RECORDED_VALUE_MASK, 7.0),
        }
        .into_metric("cpu".to_string());

        match decoded_metric(event).value() {
            MetricValue::Gauge { value } => {
                assert_eq!(value.to_bits(), PROMETHEUS_STALE_NAN.to_bits());
            }
            other => panic!("expected a gauge, got {other:?}"),
        }
    }

    #[test]
    fn unknown_data_point_flags_are_ignored() {
        // Bit 1 is reserved, not NO_RECORDED_VALUE. A naive `flags != 0` would get this wrong.
        let event = GaugeMetric {
            resource: None,
            scope: None,
            point: stale_number_point(2, 5.0),
        }
        .into_metric("cpu".to_string());

        match decoded_metric(event).value() {
            MetricValue::Gauge { value } => assert_eq!(value.to_bits(), 5.0_f64.to_bits()),
            other => panic!("expected a gauge, got {other:?}"),
        }
    }

    #[test]
    fn no_recorded_value_histogram_decodes_sum_to_stale_nan() {
        let event = HistogramMetric {
            aggregation_temporality: AggregationTemporality::Cumulative as i32,
            resource: None,
            scope: None,
            point: HistogramDataPoint {
                count: 0,
                sum: None,
                bucket_counts: vec![0],
                flags: NO_RECORDED_VALUE_MASK,
                ..Default::default()
            },
        }
        .into_metric("latency".to_string());

        match decoded_metric(event).value() {
            MetricValue::AggregatedHistogram { count, sum, .. } => {
                assert_eq!(*count, 0);
                // `Some` is what makes a prometheus_remote_write sink emit the marker.
                assert_eq!(
                    sum.expect("sum must be Some").to_bits(),
                    PROMETHEUS_STALE_NAN.to_bits()
                );
            }
            other => panic!("expected an aggregated histogram, got {other:?}"),
        }
    }

    #[test]
    fn no_recorded_value_exponential_histogram_decodes_sum_to_stale_nan() {
        let event = ExpHistogramMetric {
            aggregation_temporality: AggregationTemporality::Cumulative as i32,
            resource: None,
            scope: None,
            point: ExponentialHistogramDataPoint {
                count: 0,
                sum: None,
                flags: NO_RECORDED_VALUE_MASK,
                ..Default::default()
            },
        }
        .into_metric("latency".to_string());

        match decoded_metric(event).value() {
            MetricValue::AggregatedHistogram { sum, .. } => {
                assert_eq!(
                    sum.expect("sum must be Some").to_bits(),
                    PROMETHEUS_STALE_NAN.to_bits()
                );
            }
            other => panic!("expected an aggregated histogram, got {other:?}"),
        }
    }

    #[test]
    fn no_recorded_value_summary_decodes_sum_and_quantiles_to_stale_nan() {
        let event = SummaryMetric {
            resource: None,
            scope: None,
            point: SummaryDataPoint {
                count: 3,
                sum: 6.0,
                quantile_values: vec![
                    ValueAtQuantile {
                        quantile: 0.5,
                        value: 1.0,
                    },
                    ValueAtQuantile {
                        quantile: 0.99,
                        value: 3.0,
                    },
                ],
                flags: NO_RECORDED_VALUE_MASK,
                ..Default::default()
            },
        }
        .into_metric("latency".to_string());

        match decoded_metric(event).value() {
            MetricValue::AggregatedSummary {
                quantiles,
                count,
                sum,
            } => {
                assert_eq!(*count, 3);
                assert_eq!(sum.to_bits(), PROMETHEUS_STALE_NAN.to_bits());
                assert_eq!(quantiles.len(), 2);
                for quantile in quantiles {
                    assert_eq!(quantile.value.to_bits(), PROMETHEUS_STALE_NAN.to_bits());
                }
            }
            other => panic!("expected an aggregated summary, got {other:?}"),
        }
    }

    /// A flagged **delta** Sum decodes to 0.0, not the staleness NaN. Adding NaN to a running
    /// total poisons it and corrupts every subsequent valid sample; 0.0 is a safe no-op.
    #[test]
    fn no_recorded_value_delta_sum_decodes_to_zero_not_stale_nan() {
        for is_monotonic in [true, false] {
            let event = SumMetric {
                aggregation_temporality: AggregationTemporality::Delta as i32,
                resource: None,
                scope: None,
                is_monotonic,
                point: stale_number_point(NO_RECORDED_VALUE_MASK, 0.0),
            }
            .into_metric("requests".to_string());

            match (is_monotonic, decoded_metric(event).value().clone()) {
                (true, MetricValue::Counter { value }) | (false, MetricValue::Gauge { value }) => {
                    assert_eq!(value.to_bits(), 0.0_f64.to_bits());
                }
                (_, other) => panic!("unexpected metric value {other:?}"),
            }
        }
    }

    /// A flagged **delta** histogram decodes with sum = None, not Some(NaN). Adding NaN to a
    /// histogram sum through `MetricValue::add` would propagate NaN to all future samples.
    #[test]
    fn no_recorded_value_delta_histogram_decodes_sum_to_none() {
        let event = HistogramMetric {
            aggregation_temporality: AggregationTemporality::Delta as i32,
            resource: None,
            scope: None,
            point: HistogramDataPoint {
                count: 0,
                sum: None,
                bucket_counts: vec![0],
                flags: NO_RECORDED_VALUE_MASK,
                ..Default::default()
            },
        }
        .into_metric("latency".to_string());

        match decoded_metric(event).value() {
            MetricValue::AggregatedHistogram { sum, .. } => {
                assert!(sum.is_none(), "delta stale sum must be None, got {sum:?}");
            }
            other => panic!("expected an aggregated histogram, got {other:?}"),
        }
    }

    #[test]
    fn no_recorded_value_delta_exponential_histogram_decodes_sum_to_none() {
        let event = ExpHistogramMetric {
            aggregation_temporality: AggregationTemporality::Delta as i32,
            resource: None,
            scope: None,
            point: ExponentialHistogramDataPoint {
                count: 0,
                sum: None,
                flags: NO_RECORDED_VALUE_MASK,
                ..Default::default()
            },
        }
        .into_metric("latency".to_string());

        match decoded_metric(event).value() {
            MetricValue::AggregatedHistogram { sum, .. } => {
                assert!(sum.is_none(), "delta stale sum must be None, got {sum:?}");
            }
            other => panic!("expected an aggregated histogram, got {other:?}"),
        }
    }

    #[test]
    fn namespace_is_prefixed_onto_metric_name() {
        // Namespaced metrics must keep distinct OTLP identities instead of colliding on the bare
        // name. The namespace is joined with `.` (OTLP's namespace separator).
        let metric = MetricEvent::new(
            "requests",
            MetricKind::Absolute,
            MetricValue::Gauge { value: 1.0 },
        )
        .with_namespace(Some("vector"))
        .with_timestamp(Some(Utc::now()));

        let request = metric_event_to_export_request(metric).expect("should encode");
        assert_eq!(
            request.resource_metrics[0].scope_metrics[0].metrics[0].name,
            "vector.requests"
        );

        // No namespace leaves the bare name untouched.
        let metric = MetricEvent::new(
            "requests",
            MetricKind::Absolute,
            MetricValue::Gauge { value: 1.0 },
        )
        .with_timestamp(Some(Utc::now()));
        let request = metric_event_to_export_request(metric).expect("should encode");
        assert_eq!(
            request.resource_metrics[0].scope_metrics[0].metrics[0].name,
            "requests"
        );
    }

    #[test]
    fn gauge_to_otlp_gauge() {
        let attrs = vec![str_to_key_value("host", TagValue::from("localhost"))];
        let metric = MetricEvent::new(
            "cpu",
            MetricKind::Absolute,
            MetricValue::Gauge { value: 12.5 },
        );

        let data = metric_value_to_data(metric.value().clone(), metric.kind(), 5, 0, attrs.clone())
            .unwrap();
        let point = number_data_point(data);
        assert_eq!(point.value, Some(NumberDataPointValue::AsDouble(12.5)));
        assert_eq!(point.attributes, attrs);
    }

    #[test]
    fn aggregated_histogram_to_otlp_histogram() {
        let buckets = vec![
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
        ];
        let metric = MetricEvent::new(
            "latency",
            MetricKind::Absolute,
            MetricValue::AggregatedHistogram {
                buckets,
                count: 6,
                sum: Some(10.0),
            },
        );

        let data =
            metric_value_to_data(metric.value().clone(), metric.kind(), 42, 0, Vec::new()).unwrap();
        match data {
            Data::Histogram(histogram) => {
                let point = histogram.data_points.into_iter().next().unwrap();
                assert_eq!(point.bucket_counts, vec![1, 2, 3]);
                // Explicit +Inf bucket: drop only its bound, keep every count. N counts, N-1 bounds.
                assert_eq!(point.explicit_bounds, vec![1.0, 2.0]);
                assert_eq!(point.count, 6);
                assert_eq!(point.sum, Some(10.0));
            }
            other => panic!("expected Data::Histogram, got {other:?}"),
        }
    }

    #[test]
    fn prometheus_histogram_appends_overflow_bucket() {
        // Prometheus-derived histograms carry only finite bounds; `count` (6) exceeds the sum of
        // bucket counts (1 + 2 = 3), the extra 3 being observations above the last bound.
        let buckets = vec![
            Bucket {
                upper_limit: 1.0,
                count: 1,
            },
            Bucket {
                upper_limit: 2.0,
                count: 2,
            },
        ];
        let metric = MetricEvent::new(
            "latency",
            MetricKind::Absolute,
            MetricValue::AggregatedHistogram {
                buckets,
                count: 6,
                sum: Some(10.0),
            },
        );

        let data =
            metric_value_to_data(metric.value().clone(), metric.kind(), 42, 0, Vec::new()).unwrap();
        match data {
            Data::Histogram(histogram) => {
                let point = histogram.data_points.into_iter().next().unwrap();
                // Every finite bound is kept; the overflow (6 - 3 = 3) becomes the +Inf bucket.
                assert_eq!(point.explicit_bounds, vec![1.0, 2.0]);
                assert_eq!(point.bucket_counts, vec![1, 2, 3]);
                // OTLP invariant: bounds.len() + 1 == counts.len(), and count == sum(counts).
                assert_eq!(point.explicit_bounds.len() + 1, point.bucket_counts.len());
                assert_eq!(point.count, point.bucket_counts.iter().sum::<u64>());
            }
            other => panic!("expected Data::Histogram, got {other:?}"),
        }
    }

    #[test]
    fn aggregated_summary_to_otlp_summary() {
        let quantiles = vec![
            Quantile {
                quantile: 0.5,
                value: 10.0,
            },
            Quantile {
                quantile: 0.99,
                value: 20.0,
            },
        ];
        let metric = MetricEvent::new(
            "response_time",
            MetricKind::Absolute,
            MetricValue::AggregatedSummary {
                quantiles,
                count: 100,
                sum: 1000.0,
            },
        );

        let data =
            metric_value_to_data(metric.value().clone(), metric.kind(), 1, 0, Vec::new()).unwrap();
        match data {
            Data::Summary(summary) => {
                let point = summary.data_points.into_iter().next().unwrap();
                assert_eq!(point.count, 100);
                // The sum is copied unchanged, so require identical bits.
                assert_eq!(point.sum.to_bits(), 1000.0_f64.to_bits());
                assert_eq!(
                    point.quantile_values,
                    vec![
                        ValueAtQuantile {
                            quantile: 0.5,
                            value: 10.0
                        },
                        ValueAtQuantile {
                            quantile: 0.99,
                            value: 20.0
                        },
                    ]
                );
            }
            other => panic!("expected Data::Summary, got {other:?}"),
        }
    }
}
