#![deny(warnings)]

use std::{collections::BTreeMap, convert::TryFrom};

use indexmap::IndexMap;
use snafu::ResultExt;

mod line;

pub use line::ErrorKind;
use line::{Line, Metric, MetricKind};

pub const METRIC_NAME_LABEL: &str = "__name__";

#[allow(warnings)] // Ignore some clippy warnings
pub mod proto {
    include!(concat!(env!("OUT_DIR"), "/prometheus.rs"));

    pub use metric_metadata::MetricType;

    impl MetricType {
        pub fn as_str(&self) -> &'static str {
            match self {
                MetricType::Counter => "counter",
                MetricType::Gauge => "gauge",
                MetricType::Histogram => "histogram",
                MetricType::Summary => "summary",
                MetricType::Gaugehistogram => "gaugehistogram",
                MetricType::Info => "info",
                MetricType::Stateset => "stateset",
                MetricType::Unknown => "unknown",
            }
        }
    }
}

#[derive(Debug, snafu::Snafu, PartialEq)]
pub enum ParserError {
    #[snafu(display("{}, line: `{}`", kind, line))]
    WithLine {
        line: String,
        #[snafu(source)]
        kind: ErrorKind,
    },
    #[snafu(display("expected \"le\" tag for histogram metric"))]
    ExpectedLeTag,
    #[snafu(display("expected \"quantile\" tag for summary metric"))]
    ExpectedQuantileTag,

    #[snafu(display("error parsing label value: {}", error))]
    ParseLabelValue {
        #[snafu(source)]
        error: ErrorKind,
    },

    #[snafu(display("expected value in range [0, {}], found: {}", max, value))]
    ValueOutOfRange { value: f64, max: u64 },

    #[snafu(display("multiple metric kinds given for metric name `{}`", name))]
    MultipleMetricKinds { name: String },
    #[snafu(display("request is missing metric name label"))]
    RequestNoNameLabel,
    #[snafu(display("native histogram schema must be between -4 and 8"))]
    UnsupportedNativeHistogramSchema,
}

vector_common::impl_event_data_eq!(ParserError);

/// Defines how the parser should behave when encountering metadata conflicts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MetadataConflictStrategy {
    /// Silently ignore metadata conflicts, keeping the first metadata entry.
    Ignore,
    /// Reject requests with conflicting metadata.
    #[default]
    Reject,
}

#[derive(Debug, Eq, Hash, PartialEq)]
pub struct GroupKey {
    pub timestamp: Option<i64>,
    pub labels: BTreeMap<String, String>,
}

#[derive(Debug, Default, PartialEq)]
pub struct SummaryQuantile {
    pub quantile: f64,
    pub value: f64,
}

#[derive(Debug, Default, PartialEq)]
pub struct SummaryMetric {
    pub quantiles: Vec<SummaryQuantile>,
    pub sum: f64,
    pub count: u64,
}

#[derive(Debug, Default, PartialEq, PartialOrd)]
pub struct HistogramBucket {
    pub bucket: f64,
    pub count: u64,
}

#[derive(Debug, Default, PartialEq)]
pub struct HistogramMetric {
    pub buckets: Vec<HistogramBucket>,
    /// `None` when the exposition carried no `_sum` series.
    ///
    /// The [OpenMetrics histogram specification][spec] only recommends that series ("SHOULD contain
    /// Sum"), and forbids it outright once negative bucket thresholds are in play, so its absence is
    /// legitimate and must stay distinguishable from a reported sum of zero. Summaries are the
    /// opposite case: a missing `_sum` there is [specified to mean zero][otel-compat], which is why
    /// [`SummaryMetric::sum`] is not optional.
    ///
    /// [spec]: https://prometheus.io/docs/specs/om/open_metrics_spec/#histogram
    /// [otel-compat]: https://github.com/open-telemetry/opentelemetry-specification/blob/main/specification/compatibility/prometheus_and_openmetrics.md#summaries
    pub sum: Option<f64>,
    pub count: u64,
}

#[derive(Debug, Default, PartialEq)]
pub struct SimpleMetric {
    pub value: f64,
}

/// A Prometheus native (exponential) histogram received via remote write.
///
/// The raw proto representation is preserved so that downstream code can convert it into Vector's internal
/// `NativeHistogram` metric type without loss of information.
#[derive(Debug, PartialEq)]
pub struct NativeHistogramMetric {
    pub histogram: proto::Histogram,
}

type MetricMap<T> = IndexMap<GroupKey, T>;

#[derive(Debug)]
pub enum GroupKind {
    Summary(MetricMap<SummaryMetric>),
    Histogram(MetricMap<HistogramMetric>),
    NativeHistogram(MetricMap<NativeHistogramMetric>),
    Gauge(MetricMap<SimpleMetric>),
    Counter(MetricMap<SimpleMetric>),
    Untyped(MetricMap<SimpleMetric>),
}

impl GroupKind {
    fn new(kind: MetricKind) -> Self {
        match kind {
            MetricKind::Histogram => Self::Histogram(IndexMap::default()),
            MetricKind::Summary => Self::Summary(IndexMap::default()),
            MetricKind::Counter => Self::Counter(IndexMap::default()),
            MetricKind::Gauge => Self::Gauge(IndexMap::default()),
            MetricKind::Untyped => Self::Untyped(IndexMap::default()),
        }
    }

    fn new_untyped(key: GroupKey, value: f64) -> Self {
        let mut metrics = IndexMap::default();
        metrics.insert(key, SimpleMetric { value });
        Self::Untyped(metrics)
    }

    fn matches_kind(&self, kind: MetricKind) -> bool {
        match self {
            Self::Counter { .. } => kind == MetricKind::Counter,
            Self::Gauge { .. } => kind == MetricKind::Gauge,
            Self::Histogram { .. } | Self::NativeHistogram { .. } => kind == MetricKind::Histogram,
            Self::Summary { .. } => kind == MetricKind::Summary,
            Self::Untyped { .. } => true,
        }
    }

    /// Err(_) if there are irrecoverable error.
    /// Ok(Some(metric)) if this metric belongs to another group.
    /// Ok(None) pushed successfully.
    fn try_push(
        &mut self,
        prefix_len: usize,
        metric: Metric,
    ) -> Result<Option<Metric>, ParserError> {
        #[expect(
            clippy::string_slice,
            reason = "prefix_len is always self.name.len(), a valid UTF-8 boundary"
        )]
        let suffix = &metric.name[prefix_len..];
        let mut key = GroupKey {
            timestamp: metric.timestamp,
            labels: metric.labels,
        };
        let value = metric.value;

        match self {
            Self::Counter(metrics) | Self::Gauge(metrics) | Self::Untyped(metrics) => {
                if !suffix.is_empty() {
                    return Ok(Some(Metric {
                        name: metric.name,
                        timestamp: key.timestamp,
                        labels: key.labels,
                        value,
                    }));
                }
                metrics.insert(key, SimpleMetric { value });
            }
            Self::Histogram(metrics) => match suffix {
                "_bucket" => {
                    let bucket = key.labels.remove("le").ok_or(ParserError::ExpectedLeTag)?;
                    let (_, bucket) = line::Metric::parse_value(&bucket)
                        .map_err(Into::into)
                        .context(ParseLabelValueSnafu)?;
                    let count = try_f64_to_u64(metric.value)?;
                    matching_group(metrics, key)
                        .buckets
                        .push(HistogramBucket { bucket, count });
                }
                "_sum" => {
                    let sum = metric.value;
                    matching_group(metrics, key).sum = Some(sum);
                }
                "_count" => {
                    let count = try_f64_to_u64(metric.value)?;
                    matching_group(metrics, key).count = count;
                }
                _ => {
                    return Ok(Some(Metric {
                        name: metric.name,
                        timestamp: key.timestamp,
                        labels: key.labels,
                        value,
                    }));
                }
            },
            // Native histograms only receive data via proto Histogram messages, not float samples.
            // If a float sample is pushed to a native histogram group, bounce it back to be
            // reprocessed as a separate group.
            Self::NativeHistogram(_) => {
                return Ok(Some(Metric {
                    name: metric.name,
                    timestamp: key.timestamp,
                    labels: key.labels,
                    value,
                }));
            }
            Self::Summary(metrics) => match suffix {
                "" => {
                    let quantile = key
                        .labels
                        .remove("quantile")
                        .ok_or(ParserError::ExpectedQuantileTag)?;
                    let value = metric.value;
                    let (_, quantile) = line::Metric::parse_value(&quantile)
                        .map_err(Into::into)
                        .context(ParseLabelValueSnafu)?;
                    matching_group(metrics, key)
                        .quantiles
                        .push(SummaryQuantile { quantile, value });
                }
                "_sum" => {
                    let sum = metric.value;
                    matching_group(metrics, key).sum = sum;
                }
                "_count" => {
                    let count = try_f64_to_u64(metric.value)?;
                    matching_group(metrics, key).count = count;
                }
                _ => {
                    return Ok(Some(Metric {
                        name: metric.name,
                        timestamp: key.timestamp,
                        labels: key.labels,
                        value,
                    }));
                }
            },
        }
        Ok(None)
    }
}

#[derive(Debug)]
pub struct MetricGroup {
    pub name: String,
    pub metrics: GroupKind,
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Preserve existing range checks and truncation semantics pending numeric-boundary review"
)]
fn try_f64_to_u64(f: f64) -> Result<u64, ParserError> {
    if 0.0 <= f && f <= u64::MAX as f64 {
        Ok(f as u64)
    } else {
        Err(ParserError::ValueOutOfRange {
            value: f,
            max: u64::MAX,
        })
    }
}

impl MetricGroup {
    fn new(name: String, kind: MetricKind) -> Self {
        let metrics = GroupKind::new(kind);
        MetricGroup { name, metrics }
    }

    // For cases where a metric group was not defined with `# TYPE ...`.
    fn new_untyped(metric: Metric) -> Self {
        let Metric {
            name,
            labels,
            value,
            timestamp,
        } = metric;
        let key = GroupKey { timestamp, labels };
        MetricGroup {
            name,
            metrics: GroupKind::new_untyped(key, value),
        }
    }

    /// `Err(_)` if there are irrecoverable error.
    /// `Ok(Some(metric))` if this metric belongs to another group.
    /// `Ok(None)` pushed successfully.
    fn try_push(&mut self, metric: Metric) -> Result<Option<Metric>, ParserError> {
        if !metric.name.starts_with(&self.name) {
            return Ok(Some(metric));
        }
        self.metrics.try_push(self.name.len(), metric)
    }
}

fn matching_group<T: Default>(values: &mut MetricMap<T>, group: GroupKey) -> &mut T {
    values.entry(group).or_default()
}

/// Parse the given text input, and group the result into higher-level
/// metric types based on the declared types in the text.
///
/// # Errors
///
/// Returns an error if a line is malformed or a metric cannot be grouped, including
/// missing histogram or summary labels and counts outside the supported range.
pub fn parse_text(input: &str) -> Result<Vec<MetricGroup>, ParserError> {
    let mut groups = Vec::new();

    for line in input.lines() {
        let line = Line::parse(line).with_context(|_| WithLineSnafu {
            line: line.to_owned(),
        })?;
        if let Some(line) = line {
            match line {
                Line::Header(header) => {
                    groups.push(MetricGroup::new(header.metric_name, header.kind));
                }
                Line::Metric(metric) => {
                    let metric = match groups.last_mut() {
                        Some(group) => group.try_push(metric)?,
                        None => Some(metric),
                    };
                    if let Some(metric) = metric {
                        groups.push(MetricGroup::new_untyped(metric));
                    }
                }
            }
        }
    }

    Ok(groups)
}

#[derive(Default)]
struct MetricGroupSet {
    samples: IndexMap<String, GroupKind>,
    // Native payloads must not replace classic histogram groups with the same family name.
    histograms: IndexMap<String, MetricMap<NativeHistogramMetric>>,
}

impl MetricGroupSet {
    fn get_group<'a>(&'a mut self, name: &str) -> (usize, &'a String, &'a mut GroupKind) {
        let name = if self.samples.contains_key(name) {
            name
        } else if let Some(base) = name
            .strip_suffix("_bucket")
            .filter(|b| self.samples.contains_key(*b))
        {
            base
        } else if let Some(base) = name
            .strip_suffix("_sum")
            .filter(|b| self.samples.contains_key(*b))
        {
            base
        } else if let Some(base) = name
            .strip_suffix("_count")
            .filter(|b| self.samples.contains_key(*b))
        {
            base
        } else {
            self.samples
                .insert(name.into(), GroupKind::new(MetricKind::Untyped));
            name
        };
        self.samples.get_full_mut(name).unwrap()
    }

    fn insert_metadata(
        &mut self,
        name: String,
        kind: MetricKind,
        metadata_conflict_strategy: MetadataConflictStrategy,
    ) -> Result<(), ParserError> {
        match self.samples.get(&name) {
            Some(group) if !group.matches_kind(kind) => {
                if matches!(metadata_conflict_strategy, MetadataConflictStrategy::Reject) {
                    Err(ParserError::MultipleMetricKinds { name })
                } else {
                    Ok(())
                }
            }
            Some(_) => Ok(()), // metadata already exists and is the right type
            None => {
                self.samples.insert(name, GroupKind::new(kind));
                Ok(())
            }
        }
    }

    fn insert_sample(
        &mut self,
        name: &str,
        labels: &BTreeMap<String, String>,
        sample: &proto::Sample,
    ) -> Result<(), ParserError> {
        let (_, basename, group) = self.get_group(name);
        if let Some(metric) = group.try_push(
            basename.len(),
            Metric {
                name: name.into(),
                labels: labels.clone(),
                value: sample.value,
                timestamp: Some(sample.timestamp),
            },
        )? {
            let key = GroupKey {
                timestamp: metric.timestamp,
                labels: metric.labels,
            };
            let group = GroupKind::new_untyped(key, metric.value);
            self.samples.insert(metric.name, group);
        }
        Ok(())
    }

    fn insert_native_histogram(
        &mut self,
        name: &str,
        labels: &BTreeMap<String, String>,
        histogram: proto::Histogram,
    ) -> Result<(), ParserError> {
        if !(-4..=8).contains(&histogram.schema) {
            return Err(ParserError::UnsupportedNativeHistogramSchema);
        }
        let key = GroupKey {
            timestamp: Some(histogram.timestamp),
            labels: labels.clone(),
        };

        self.histograms
            .entry(name.into())
            .or_default()
            .insert(key, NativeHistogramMetric { histogram });
        Ok(())
    }

    fn finish(self) -> Vec<MetricGroup> {
        self.samples
            .into_iter()
            .map(|(name, metrics)| {
                // Remote write carries no type for untyped/unknown series, so infer
                // counters from the conventional `_total` suffix.
                let metrics = match metrics {
                    GroupKind::Untyped(metrics) if name.ends_with("_total") => {
                        GroupKind::Counter(metrics)
                    }
                    metrics => metrics,
                };
                MetricGroup { name, metrics }
            })
            .chain(
                self.histograms
                    .into_iter()
                    .map(|(name, metrics)| MetricGroup {
                        name,
                        metrics: GroupKind::NativeHistogram(metrics),
                    }),
            )
            .collect()
    }
}

/// Parse the given `remote_write` request, grouping the metrics into
/// higher-level metric types based on the metadata.
///
/// # Errors
///
/// Returns an error for rejected metadata conflicts, missing metric names, or
/// invalid metric labels or counts.
pub fn parse_request(
    request: proto::WriteRequest,
    metadata_conflict_strategy: MetadataConflictStrategy,
) -> Result<Vec<MetricGroup>, ParserError> {
    let mut groups = MetricGroupSet::default();

    for metadata in request.metadata {
        let name = metadata.metric_family_name;
        let kind = proto::MetricType::try_from(metadata.r#type)
            .unwrap_or(proto::MetricType::Unknown)
            .into();
        groups.insert_metadata(name, kind, metadata_conflict_strategy)?;
    }

    for timeseries in request.timeseries {
        let mut labels: BTreeMap<String, String> = timeseries
            .labels
            .into_iter()
            .map(|label| (label.name, label.value))
            .collect();
        let Some(name) = labels.remove(METRIC_NAME_LABEL) else {
            return Err(ParserError::RequestNoNameLabel);
        };

        for sample in timeseries.samples {
            groups.insert_sample(&name, &labels, &sample)?;
        }
        for histogram in timeseries.histograms {
            groups.insert_native_histogram(&name, &labels, histogram)?;
        }
    }

    Ok(groups.finish())
}

impl From<proto::MetricType> for MetricKind {
    fn from(kind: proto::MetricType) -> Self {
        use proto::MetricType::{Counter, Gauge, Gaugehistogram, Histogram, Summary};
        match kind {
            Counter => MetricKind::Counter,
            Gauge => MetricKind::Gauge,
            Histogram | Gaugehistogram => MetricKind::Histogram,
            Summary => MetricKind::Summary,
            _ => MetricKind::Untyped,
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    macro_rules! match_group {
        ($group:expr, $name:literal, $kind:ident => $inner:expr) => {{
            assert_eq!($group.name, $name);
            let inner = $inner;
            match &$group.metrics {
                GroupKind::$kind(metrics) => inner(metrics),
                _ => panic!("Invalid metric group type"),
            }
        }};
    }

    macro_rules! labels {
        () => { BTreeMap::new() };
        ( $( $name:ident => $value:literal ),* ) => {{
            let mut result = BTreeMap::<String, String>::new();
            $( result.insert(stringify!($name).into(), $value.to_string()); )*
            result
        }};
    }

    macro_rules! simple_metric {
        ( $timestamp:expr, $labels:expr, $value:expr ) => {
            (
                &GroupKey {
                    timestamp: $timestamp,
                    labels: $labels,
                },
                &SimpleMetric { value: $value },
            )
        };
    }

    #[test]
    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(
        clippy::too_many_lines,
        reason = "Keep the existing multi-metric fixture and its assertions together"
    )]
    fn test_parse_text() {
        let input = r#"
            # HELP http_requests_total The total number of HTTP requests.
            # TYPE http_requests_total counter
            http_requests_total{method="post",code="200"} 1027 1395066363000
            http_requests_total{method="post",code="400"}    3 1395066363000

            # Escaping in label values:
            msdos_file_access_time_seconds{path="C:\\DIR\\FILE.TXT",error="Cannot find file:\n\"FILE.TXT\""} 1.458255915e9

            # Minimalistic line:
            metric_without_timestamp_and_labels 12.47

            # A weird metric from before the epoch:
            something_weird{problem="division by zero"} +Inf -3982045

            # A histogram, which has a pretty complex representation in the text format:
            # HELP http_request_duration_seconds A histogram of the request duration.
            # TYPE http_request_duration_seconds histogram
            http_request_duration_seconds_bucket{le="0.05"} 24054
            http_request_duration_seconds_bucket{le="0.1"} 33444
            http_request_duration_seconds_bucket{le="0.2"} 100392
            http_request_duration_seconds_bucket{le="0.5"} 129389
            http_request_duration_seconds_bucket{le="1"} 133988
            http_request_duration_seconds_bucket{le="+Inf"} 144320
            http_request_duration_seconds_sum 53423
            http_request_duration_seconds_count 144320

            # A histogram with a very large count.
            # HELP go_gc_heap_allocs_by_size_bytes A histogram of something gc
            # TYPE go_gc_heap_allocs_by_size_bytes histogram
            go_gc_heap_allocs_by_size_bytes_bucket{le="24.999999999999996"} 1.8939392877e+10
            go_gc_heap_allocs_by_size_bytes_sum 5
            go_gc_heap_allocs_by_size_bytes_count 10

            # Finally a summary, which has a complex representation, too:
            # HELP rpc_duration_seconds A summary of the RPC duration in seconds.
            # TYPE rpc_duration_seconds summary
            rpc_duration_seconds{quantile="0.01"} 3102
            rpc_duration_seconds{quantile="0.05"} 3272
            rpc_duration_seconds{quantile="0.5"} 4773
            rpc_duration_seconds{quantile="0.9"} 9001
            rpc_duration_seconds{quantile="0.99"} 76656
            rpc_duration_seconds_sum 1.7560473e+07
            rpc_duration_seconds_count 4.588206224e+09
            "#;
        let output = parse_text(input).unwrap();
        assert_eq!(output.len(), 7);
        match_group!(output[0], "http_requests_total", Counter => |metrics: &MetricMap<SimpleMetric>| {
            assert_eq!(metrics.len(), 2);
            assert_eq!(
                metrics.get_index(0).unwrap(),
                simple_metric!(Some(1_395_066_363_000), labels!(method => "post", code => 200), 1027.0)
            );
            assert_eq!(
                metrics.get_index(1).unwrap(),
                simple_metric!(Some(1_395_066_363_000), labels!(method => "post", code => 400), 3.0)
            );
        });
        match_group!(output[1], "msdos_file_access_time_seconds", Untyped => |metrics: &MetricMap<SimpleMetric>| {
            assert_eq!(metrics.len(), 1);
            assert_eq!(metrics.get_index(0).unwrap(), simple_metric!(
                None,
                labels!(path => "C:\\DIR\\FILE.TXT", error => "Cannot find file:\n\"FILE.TXT\""),
                1.458_255_915e9
            ));
        });
        match_group!(output[2], "metric_without_timestamp_and_labels", Untyped => |metrics: &MetricMap<SimpleMetric>| {
            assert_eq!(metrics.len(), 1);
            assert_eq!(metrics.get_index(0).unwrap(), simple_metric!(None, labels!(), 12.47));
        });
        match_group!(output[3], "something_weird", Untyped => |metrics: &MetricMap<SimpleMetric>| {
            assert_eq!(metrics.len(), 1);
            assert_eq!(
                metrics.get_index(0).unwrap(),
                simple_metric!(Some(-3_982_045), labels!(problem => "division by zero"), f64::INFINITY)
            );
        });
        match_group!(output[4], "http_request_duration_seconds", Histogram => |metrics: &MetricMap<HistogramMetric>| {
            assert_eq!(metrics.len(), 1);
            assert_eq!(metrics.get_index(0).unwrap(), (
                &GroupKey {
                    timestamp: None,
                    labels: labels!(),
                },
                &HistogramMetric {
                    buckets: vec![
                        HistogramBucket { bucket: 0.05, count: 24054 },
                        HistogramBucket { bucket: 0.1, count: 33444 },
                        HistogramBucket { bucket: 0.2, count: 100_392 },
                        HistogramBucket { bucket: 0.5, count: 129_389 },
                        HistogramBucket { bucket: 1.0, count: 133_988 },
                        HistogramBucket { bucket: f64::INFINITY, count: 144_320 },
                    ],
                    count: 144_320,
                    sum: Some(53423.0),
                },
            ));
        });
        match_group!(output[5], "go_gc_heap_allocs_by_size_bytes", Histogram => |metrics: &MetricMap<HistogramMetric>| {
            assert_eq!(metrics.len(), 1);
            assert_eq!(metrics.get_index(0).unwrap(), (
                &GroupKey {
                    timestamp: None,
                    labels: labels!(),
                },
                &HistogramMetric {
                    buckets: vec![
                        HistogramBucket { bucket: 24.999_999_999_999_996, count: 18_939_392_877},
                    ],
                    count: 10,
                    sum: Some(5.0),
                },
            ));
        });
        match_group!(output[6], "rpc_duration_seconds", Summary => |metrics: &MetricMap<SummaryMetric>| {
            assert_eq!(metrics.len(), 1);
            assert_eq!(metrics.get_index(0).unwrap(), (
                &GroupKey {
                    timestamp: None,
                    labels: labels!(),
                },
                &SummaryMetric {
                    quantiles: vec![
                        SummaryQuantile { quantile: 0.01, value: 3102.0 },
                        SummaryQuantile { quantile: 0.05, value: 3272.0 },
                        SummaryQuantile { quantile: 0.5, value: 4773.0 },
                        SummaryQuantile { quantile: 0.9, value: 9001.0 },
                        SummaryQuantile { quantile: 0.99, value: 76656.0 },
                    ],
                    count: 4_588_206_224,
                    sum: 1.756_047_3e+07,
                },
            ));
        });
    }

    #[test]
    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(
        clippy::cast_precision_loss,
        reason = "Exercise the existing rounded u64 maximum conversion boundary"
    )]
    fn test_f64_to_u64() {
        let value = -1.0;
        let error = try_f64_to_u64(value).unwrap_err();
        assert_eq!(
            error,
            ParserError::ValueOutOfRange {
                value,
                max: u64::MAX
            }
        );

        let value = f64::NAN;
        let error = try_f64_to_u64(value).unwrap_err();
        assert!(
            matches!(error, ParserError::ValueOutOfRange { value, max: u64::MAX} if value.is_nan())
        );

        let value = f64::INFINITY;
        let error = try_f64_to_u64(value).unwrap_err();
        assert_eq!(
            error,
            ParserError::ValueOutOfRange {
                value,
                max: u64::MAX
            }
        );

        let value = f64::NEG_INFINITY;
        let error = try_f64_to_u64(value).unwrap_err();
        assert_eq!(
            error,
            ParserError::ValueOutOfRange {
                value,
                max: u64::MAX
            }
        );

        assert_eq!(try_f64_to_u64(0.0).unwrap(), 0);
        assert_eq!(try_f64_to_u64(u64::MAX as f64).unwrap(), u64::MAX);

        // The following tests fails because we lose accuracy converting from u64 to f64
        // assert_eq!(try_f64_to_u64((u64::MAX - 1) as f64).unwrap(), u64::MAX - 1);
    }

    #[test]
    fn test_errors() {
        let input = r#"name{registry="default" content_type="html"} 1890"#;
        let error = parse_text(input).unwrap_err();
        assert!(matches!(
            error,
            ParserError::WithLine {
                kind: ErrorKind::ExpectedChar { expected: ',', .. },
                ..
            }
        ));

        let input = r"# TYPE a counte";
        let error = parse_text(input).unwrap_err();
        assert!(matches!(
            error,
            ParserError::WithLine {
                kind: ErrorKind::InvalidMetricKind { .. },
                ..
            }
        ));

        let input = r"# TYPEabcd asdf";
        let error = parse_text(input).unwrap_err();
        assert!(matches!(
            error,
            ParserError::WithLine {
                kind: ErrorKind::ExpectedSpace { .. },
                ..
            }
        ));

        let input = r#"name{registry="} 1890"#;
        let error = parse_text(input).unwrap_err();
        assert!(matches!(
            error,
            ParserError::WithLine {
                kind: ErrorKind::ExpectedChar { expected: '"', .. },
                ..
            }
        ));

        let input = r"name{registry=} 1890";
        let error = parse_text(input).unwrap_err();
        assert!(matches!(
            error,
            ParserError::WithLine {
                kind: ErrorKind::ExpectedChar { expected: '"', .. },
                ..
            }
        ));

        let input = r"name abcd";
        let error = parse_text(input).unwrap_err();
        assert!(matches!(
            error,
            ParserError::WithLine {
                kind: ErrorKind::ParseFloatError { .. },
                ..
            }
        ));
    }

    macro_rules! write_request {
        (
            [ $( $name:literal = $type:ident ),* ],
            [
                $( [ $( $label:ident => $value:literal ),* ] => [ $( $sample:literal @ $timestamp:literal ),* ] ),*
            ]
        ) => {
            proto::WriteRequest {
                metadata: vec![
                    $( proto::MetricMetadata {
                        r#type: proto::MetricType::$type as i32,
                        metric_family_name: $name.into(),
                        help: String::default(),
                        unit: String::default(),
                    }, )*
                ],
                timeseries: vec![ $( proto::TimeSeries {
                    labels: vec![ $( proto::Label {
                        name: stringify!($label).into(),
                        value: $value.to_string(),
                    }, )* ],
                    samples: vec![
                        $( proto::Sample { value: f64::from($sample), timestamp: $timestamp as i64 }, )*
                    ],
                    histograms: vec![],
                }, )* ],
            }
        };
    }

    #[test]
    fn parse_request_empty() {
        let parsed =
            parse_request(write_request!([], []), MetadataConflictStrategy::Ignore).unwrap();
        assert!(parsed.is_empty());
    }

    #[test]
    fn parse_request_only_metadata() {
        let parsed = parse_request(
            write_request!(["one" = Counter, "two" = Gauge], []),
            MetadataConflictStrategy::Ignore,
        )
        .unwrap();
        assert_eq!(parsed.len(), 2);
        match_group!(parsed[0], "one", Counter => |metrics: &MetricMap<SimpleMetric>| {
            assert!(metrics.is_empty());
        });
        match_group!(parsed[1], "two", Gauge => |metrics: &MetricMap<SimpleMetric>| {
            assert!(metrics.is_empty());
        });
    }

    #[test]
    fn parse_request_untyped() {
        let parsed = parse_request(
            write_request!([], [ [__name__ => "one", big => "small"] => [123 @ 1_395_066_367_500] ]),
            MetadataConflictStrategy::Ignore,
        )
        .unwrap();

        assert_eq!(parsed.len(), 1);
        match_group!(parsed[0], "one", Untyped => |metrics: &MetricMap<SimpleMetric>| {
            assert_eq!(metrics.len(), 1);
            assert_eq!(
                metrics.get_index(0).unwrap(),
                simple_metric!(Some(1_395_066_367_500), labels!(big => "small"), 123.0)
            );
        });
    }

    #[test]
    fn parse_request_gauge() {
        let parsed = parse_request(
            write_request!(
                ["one" = Gauge],
                [
                    [__name__ => "one"] => [ 12 @ 1_395_066_367_600, 14 @ 1_395_066_367_800 ],
                    [__name__ => "two"] => [ 13 @ 1_395_066_367_700 ]
                ]
            ),
            MetadataConflictStrategy::Ignore,
        )
        .unwrap();

        assert_eq!(parsed.len(), 2);
        match_group!(parsed[0], "one", Gauge => |metrics: &MetricMap<SimpleMetric>| {
            assert_eq!(metrics.len(), 2);
            assert_eq!(
                metrics.get_index(0).unwrap(),
                simple_metric!(Some(1_395_066_367_600), labels!(), 12.0)
            );
            assert_eq!(
                metrics.get_index(1).unwrap(),
                simple_metric!(Some(1_395_066_367_800), labels!(), 14.0)
            );
        });
        match_group!(parsed[1], "two", Untyped => |metrics: &MetricMap<SimpleMetric>| {
            assert_eq!(metrics.len(), 1);
            assert_eq!(
                metrics.get_index(0).unwrap(),
                simple_metric!(Some(1_395_066_367_700), labels!(), 13.0)
            );
        });
    }

    #[test]
    fn parse_request_counter() {
        let request = write_request!(
            ["requests_total" = Counter],
            [[__name__ => "requests_total"] => [12 @ 1_395_066_367_600]]
        );
        assert_eq!(request.metadata.len(), 1);
        assert_eq!(request.metadata[0].metric_family_name, "requests_total");
        assert_eq!(
            request.metadata[0].r#type,
            proto::MetricType::Counter as i32
        );

        let parsed = parse_request(request, MetadataConflictStrategy::Ignore).unwrap();

        assert_eq!(parsed.len(), 1);
        match_group!(parsed[0], "requests_total", Counter => |metrics: &MetricMap<SimpleMetric>| {
            assert_eq!(metrics.len(), 1);
            assert_eq!(
                metrics.get_index(0).unwrap(),
                simple_metric!(Some(1_395_066_367_600), labels!(), 12.0)
            );
        });
    }

    #[test]
    fn parse_request_counter_from_total_suffix() {
        let parsed = parse_request(
            write_request!(
                [],
                [[__name__ => "requests_total"] => [12 @ 1_395_066_367_600]]
            ),
            MetadataConflictStrategy::Ignore,
        )
        .unwrap();

        assert_eq!(parsed.len(), 1);
        match_group!(parsed[0], "requests_total", Counter => |metrics: &MetricMap<SimpleMetric>| {
            assert_eq!(metrics.len(), 1);
            assert_eq!(
                metrics.get_index(0).unwrap(),
                simple_metric!(Some(1_395_066_367_600), labels!(), 12.0)
            );
        });
    }

    #[test]
    fn parse_request_counter_from_total_suffix_with_unknown_metadata() {
        let parsed = parse_request(
            write_request!(
                ["requests_total" = Unknown],
                [[__name__ => "requests_total"] => [12 @ 1_395_066_367_600]]
            ),
            MetadataConflictStrategy::Ignore,
        )
        .unwrap();

        assert_eq!(parsed.len(), 1);
        match_group!(parsed[0], "requests_total", Counter => |metrics: &MetricMap<SimpleMetric>| {
            assert_eq!(metrics.len(), 1);
            assert_eq!(
                metrics.get_index(0).unwrap(),
                simple_metric!(Some(1_395_066_367_600), labels!(), 12.0)
            );
        });
    }

    #[test]
    fn parse_request_histogram() {
        let parsed = parse_request(
            write_request!(
                ["one" = Histogram],
                [
                    [__name__ => "one_bucket", le => "1"] => [ 15 @ 1_395_066_367_700 ],
                    [__name__ => "one_bucket", le => "+Inf"] => [ 19 @ 1_395_066_367_700 ],
                    [__name__ => "one_count"] => [ 19 @ 1_395_066_367_700 ],
                    [__name__ => "one_sum"] => [ 12 @ 1_395_066_367_700 ],
                    [__name__ => "one_total"] => [24 @ 1_395_066_367_700]
                ]
            ),
            MetadataConflictStrategy::Ignore,
        )
        .unwrap();

        assert_eq!(parsed.len(), 2);
        match_group!(parsed[0], "one", Histogram => |metrics: &MetricMap<HistogramMetric>| {
            assert_eq!(metrics.len(), 1);
            assert_eq!(
                metrics.get_index(0).unwrap(), (
                    &GroupKey {
                        timestamp: Some(1_395_066_367_700),
                        labels: labels!(),
                    },
                    &HistogramMetric {
                        buckets: vec![
                            HistogramBucket { bucket: 1.0, count: 15 },
                            HistogramBucket { bucket: f64::INFINITY, count: 19 },
                        ],
                        count: 19,
                        sum: Some(12.0),
                    })
            );
        });
        match_group!(parsed[1], "one_total", Counter => |metrics: &MetricMap<SimpleMetric>| {
            assert_eq!(metrics.len(), 1);
            assert_eq!(metrics.get_index(0).unwrap(), simple_metric!(Some(1_395_066_367_700), labels!(), 24.0));
        });
    }

    #[test]
    fn parse_request_histogram_without_sum() {
        let parsed = parse_request(
            write_request!(
                ["one" = Histogram],
                [
                    [__name__ => "one_bucket", le => "1"] => [ 15 @ 1_395_066_367_700 ],
                    [__name__ => "one_bucket", le => "+Inf"] => [ 19 @ 1_395_066_367_700 ],
                    [__name__ => "one_count"] => [ 19 @ 1_395_066_367_700 ]
                ]
            ),
            MetadataConflictStrategy::Ignore,
        )
        .unwrap();

        assert_eq!(parsed.len(), 1);
        match_group!(parsed[0], "one", Histogram => |metrics: &MetricMap<HistogramMetric>| {
            assert_eq!(metrics.len(), 1);
            let (_, metric) = metrics.get_index(0).unwrap();
            assert_eq!(metric.sum, None, "an absent `_sum` series must not read as a sum of zero");
            assert_eq!(metric.count, 19);
        });
    }

    #[test]
    fn parse_text_histogram_without_sum() {
        let parsed = parse_text(
            r#"
            # TYPE latency histogram
            latency_bucket{le="1"} 15
            latency_bucket{le="+Inf"} 19
            latency_count 19
            "#,
        )
        .unwrap();

        match_group!(parsed[0], "latency", Histogram => |metrics: &MetricMap<HistogramMetric>| {
            let (_, metric) = metrics.get_index(0).unwrap();
            assert_eq!(metric.sum, None);
        });
    }

    /// The inverse case, and the reason [`SummaryMetric::sum`] stays non-optional: the
    /// OpenTelemetry Prometheus compatibility specification requires a summary with no `_sum`
    /// series to be read as a sum of zero, where a histogram's must be left unset.
    #[test]
    fn parse_text_summary_without_sum_is_zero() {
        let parsed = parse_text(
            r#"
            # TYPE latency summary
            latency{quantile="0.5"} 4.0
            latency_count 19
            "#,
        )
        .unwrap();

        match_group!(parsed[0], "latency", Summary => |metrics: &MetricMap<SummaryMetric>| {
            let (_, metric) = metrics.get_index(0).unwrap();
            assert_eq!(
                metric,
                &SummaryMetric {
                    quantiles: vec![SummaryQuantile { quantile: 0.5, value: 4.0 }],
                    sum: 0.0,
                    count: 19,
                }
            );
        });
    }

    #[test]
    fn parse_request_summary() {
        let parsed = parse_request(
            write_request!(
                ["one" = Summary],
                [
                    [__name__ => "one", quantile => "0.5"] => [ 15 @ 1_395_066_367_700 ],
                    [__name__ => "one", quantile => "0.9"] => [ 19 @ 1_395_066_367_700 ],
                    [__name__ => "one_count"] => [ 21 @ 1_395_066_367_700 ],
                    [__name__ => "one_sum"] => [ 12 @ 1_395_066_367_700 ],
                    [__name__ => "one_total"] => [24 @ 1_395_066_367_700]
                ]
            ),
            MetadataConflictStrategy::Ignore,
        )
        .unwrap();

        assert_eq!(parsed.len(), 2);
        match_group!(parsed[0], "one", Summary => |metrics: &MetricMap<SummaryMetric>| {
            assert_eq!(metrics.len(), 1);
            assert_eq!(
                metrics.get_index(0).unwrap(), (
                    &GroupKey {
                        timestamp: Some(1_395_066_367_700),
                        labels: labels!(),
                    },
                    &SummaryMetric {
                        quantiles: vec![
                            SummaryQuantile { quantile: 0.5, value: 15.0 },
                            SummaryQuantile { quantile: 0.9, value: 19.0 },
                        ],
                        count: 21,
                        sum: 12.0,
                    })
            );
        });
        match_group!(parsed[1], "one_total", Counter => |metrics: &MetricMap<SimpleMetric>| {
            assert_eq!(metrics.len(), 1);
            assert_eq!(metrics.get_index(0).unwrap(), simple_metric!(Some(1_395_066_367_700), labels!(), 24.0));
        });
    }

    #[test]
    fn parse_request_conflicting_metadata() {
        let request = proto::WriteRequest {
            metadata: vec![
                proto::MetricMetadata {
                    r#type: proto::MetricType::Gauge as i32,
                    metric_family_name: "go_memstats_alloc_bytes".into(),
                    help: "Number of bytes allocated and still in use.".into(),
                    unit: String::default(),
                },
                proto::MetricMetadata {
                    r#type: proto::MetricType::Counter as i32,
                    metric_family_name: "go_memstats_alloc_bytes".into(),
                    help: "Total number of bytes allocated, even if freed.".into(),
                    unit: String::default(),
                },
            ],
            timeseries: vec![proto::TimeSeries {
                labels: vec![proto::Label {
                    name: "__name__".into(),
                    value: "go_memstats_alloc_bytes".into(),
                }],
                samples: vec![proto::Sample {
                    value: 12345.0,
                    timestamp: 1_395_066_367_500,
                }],
                histograms: vec![],
            }],
        };

        // Should succeed and use the first metadata entry (Gauge)
        let parsed = parse_request(request.clone(), MetadataConflictStrategy::Ignore).unwrap();
        assert_eq!(parsed.len(), 1);
        match_group!(parsed[0], "go_memstats_alloc_bytes", Gauge => |metrics: &MetricMap<SimpleMetric>| {
            assert_eq!(metrics.len(), 1);
            assert_eq!(
                metrics.get_index(0).unwrap(),
                simple_metric!(Some(1_395_066_367_500), labels!(), 12345.0)
            );
        });

        // Should fail when conflicts are rejected
        let err = parse_request(request, MetadataConflictStrategy::Reject).unwrap_err();
        assert!(matches!(
            err,
            ParserError::MultipleMetricKinds { name } if name == "go_memstats_alloc_bytes"
        ));
    }

    #[test]
    fn mixed_histogram_formats_preserve_samples_in_both_orders() {
        for metadata in [false, true] {
            for native_first in [false, true] {
                let mut request = proto::WriteRequest::default();
                if metadata {
                    request.metadata.push(proto::MetricMetadata {
                        r#type: proto::MetricType::Histogram as i32,
                        metric_family_name: "latency".into(),
                        ..Default::default()
                    });
                }
                for instance in ["a", "b"] {
                    let labels = |name: &str| {
                        vec![
                            proto::Label {
                                name: "__name__".into(),
                                value: name.into(),
                            },
                            proto::Label {
                                name: "instance".into(),
                                value: instance.into(),
                            },
                        ]
                    };
                    let native = proto::TimeSeries {
                        labels: labels("latency"),
                        histograms: [1000, 2000]
                            .into_iter()
                            .map(|timestamp| proto::Histogram {
                                count: Some(proto::histogram::Count::CountInt(3)),
                                sum: 4.0,
                                timestamp,
                                ..Default::default()
                            })
                            .collect(),
                        ..Default::default()
                    };
                    let classic = ["latency_bucket", "latency_sum", "latency_count"].map(|name| {
                        let mut labels = labels(name);
                        if name.ends_with("_bucket") {
                            labels.push(proto::Label {
                                name: "le".into(),
                                value: "+Inf".into(),
                            });
                        }
                        proto::TimeSeries {
                            labels,
                            samples: [1000, 2000]
                                .into_iter()
                                .map(|timestamp| proto::Sample {
                                    value: 3.0,
                                    timestamp,
                                })
                                .collect(),
                            ..Default::default()
                        }
                    });
                    if native_first {
                        request.timeseries.push(native.clone());
                    }
                    request.timeseries.extend(classic);
                    if !native_first {
                        request.timeseries.push(native);
                    }
                }
                let groups = parse_request(request, MetadataConflictStrategy::Reject).unwrap();
                let native = groups
                    .iter()
                    .find_map(|g| match &g.metrics {
                        GroupKind::NativeHistogram(m) => Some(m),
                        _ => None,
                    })
                    .unwrap();
                assert_eq!(native.len(), 4);
                if metadata {
                    let classic = groups
                        .iter()
                        .find_map(|g| match &g.metrics {
                            GroupKind::Histogram(m) => Some(m),
                            _ => None,
                        })
                        .unwrap();
                    assert_eq!(classic.len(), 4);
                    for point in classic.values() {
                        assert_eq!(point.count, 3);
                        assert_eq!(point.sum, Some(3.0));
                        assert_eq!(point.buckets.len(), 1);
                    }
                    assert_eq!(groups.len(), 2);
                } else {
                    // Without metadata, preserve the existing untyped representation of classic samples.
                    assert_eq!(groups.len(), 4);
                    for group in &groups {
                        if let GroupKind::Untyped(points) = &group.metrics {
                            assert_eq!(points.len(), 4);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn native_histogram_wire_format() {
        use prost::Message as _;

        // TimeSeries field 3 (exemplars) is ignored; field 4 contains count=1, timestamp=1000.
        let ts =
            proto::TimeSeries::decode(&[0x1a, 0, 0x22, 5, 0x08, 1, 0x78, 0xe8, 7][..]).unwrap();
        assert_eq!(ts.samples, [] as [proto::Sample; 0]);
        assert_eq!(ts.histograms.len(), 1);
        assert_eq!(
            ts.histograms[0].count,
            Some(proto::histogram::Count::CountInt(1))
        );
        assert_eq!(ts.histograms[0].timestamp, 1000);
    }

    #[test]
    fn native_histogram_rejects_unmodeled_custom_schema() {
        let mut groups = MetricGroupSet::default();
        assert_eq!(
            groups.insert_native_histogram(
                "latency",
                &BTreeMap::new(),
                proto::Histogram {
                    schema: -53,
                    ..Default::default()
                }
            ),
            Err(ParserError::UnsupportedNativeHistogramSchema)
        );
    }
}
