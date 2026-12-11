use std::{
    collections::{BTreeMap, btree_map::Entry},
    fmt::Write as _,
};

use chrono::Utc;
use indexmap::map::IndexMap;
use proto::histogram::{Count, ResetHint, ZeroCount};
use vector_lib::{
    event::metric::{
        MetricSketch, MetricTags, NativeHistogramBuckets, NativeHistogramCount,
        NativeHistogramResetHint, Quantile, samples_to_buckets,
    },
    prometheus::parser::{METRIC_NAME_LABEL, proto},
};

use crate::{
    event::metric::{Metric, MetricKind, MetricValue, StatisticKind},
    sinks::util::{encode_namespace, statistic::DistributionStatistic},
};

pub(super) fn metric_identifiers_have_no_line_breaks(
    metric: &Metric,
    default_namespace: Option<&str>,
) -> bool {
    let name = encode_namespace(metric.namespace().or(default_namespace), '_', metric.name());
    identifiers_have_no_line_breaks(&name, metric.tags())
}

fn identifiers_have_no_line_breaks(name: &str, tags: Option<&MetricTags>) -> bool {
    !contains_line_break(name)
        && tags.is_none_or(|tags| tags.iter_single().all(|(key, _)| !contains_line_break(key)))
}

fn contains_line_break(value: &str) -> bool {
    value.contains(['\r', '\n'])
}

pub(super) trait MetricCollector {
    type Output;

    fn new() -> Self;

    fn emit_metadata(&mut self, name: &str, fullname: &str, value: &MetricValue);

    fn emit_value(
        &mut self,
        timestamp_millis: Option<i64>,
        name: &str,
        suffix: &str,
        value: f64,
        tags: Option<&MetricTags>,
        extra: Option<(&str, String)>,
    );

    fn emit_native_histogram(
        &mut self,
        timestamp_millis: Option<i64>,
        name: &str,
        tags: Option<&MetricTags>,
        histogram: &vector_lib::event::metric::NativeHistogram,
    );

    fn finish(self) -> Self::Output;

    fn should_encode_metric(&self, _name: &str, _tags: Option<&MetricTags>) -> bool {
        true
    }

    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(clippy::too_many_lines, reason = "Keep metric variants together.")]
    #[allow(clippy::cast_precision_loss, reason = "Preserve f64 count rounding.")]
    fn encode_metric(
        &mut self,
        default_namespace: Option<&str>,
        buckets: &[f64],
        quantiles: &[f64],
        metric: &Metric,
    ) {
        let name = encode_namespace(metric.namespace().or(default_namespace), '_', metric.name());
        let name = &name;
        let tags = metric.tags();

        if !self.should_encode_metric(name, tags) {
            return;
        }

        let timestamp = metric.timestamp().map(|t| t.timestamp_millis());

        if metric.kind() == MetricKind::Absolute {
            self.emit_metadata(metric.name(), name, metric.value());

            match metric.value() {
                MetricValue::Counter { value } | MetricValue::Gauge { value } => {
                    self.emit_value(timestamp, name, "", *value, tags, None);
                }
                MetricValue::Set { values } => {
                    self.emit_value(timestamp, name, "", values.len() as f64, tags, None);
                }
                MetricValue::Distribution {
                    samples,
                    statistic: StatisticKind::Histogram,
                } => {
                    // convert distributions into aggregated histograms
                    let (buckets, count, sum) = samples_to_buckets(samples, buckets);
                    let mut bucket_count = 0.0;
                    for bucket in buckets {
                        bucket_count += bucket.count as f64;
                        self.emit_value(
                            timestamp,
                            name,
                            "_bucket",
                            bucket_count,
                            tags,
                            Some(("le", bucket.upper_limit.to_string())),
                        );
                    }
                    self.emit_value(
                        timestamp,
                        name,
                        "_bucket",
                        count as f64,
                        tags,
                        Some(("le", "+Inf".to_string())),
                    );
                    self.emit_value(timestamp, name, "_sum", sum, tags, None);
                    self.emit_value(timestamp, name, "_count", count as f64, tags, None);
                }
                MetricValue::Distribution {
                    samples,
                    statistic: StatisticKind::Summary,
                } => {
                    if let Some(statistic) = DistributionStatistic::from_samples(samples, quantiles)
                    {
                        for (q, v) in &statistic.quantiles {
                            self.emit_value(
                                timestamp,
                                name,
                                "",
                                *v,
                                tags,
                                Some(("quantile", q.to_string())),
                            );
                        }
                        self.emit_value(timestamp, name, "_sum", statistic.sum, tags, None);
                        self.emit_value(
                            timestamp,
                            name,
                            "_count",
                            statistic.count as f64,
                            tags,
                            None,
                        );
                        self.emit_value(timestamp, name, "_min", statistic.min, tags, None);
                        self.emit_value(timestamp, name, "_max", statistic.max, tags, None);
                        self.emit_value(timestamp, name, "_avg", statistic.avg, tags, None);
                    } else {
                        self.emit_value(timestamp, name, "_sum", 0.0, tags, None);
                        self.emit_value(timestamp, name, "_count", 0.0, tags, None);
                    }
                }
                MetricValue::AggregatedHistogram {
                    buckets,
                    count,
                    sum,
                } => {
                    let mut bucket_count = 0.0;
                    for bucket in buckets {
                        // Aggregated histograms are cumulative in Prometheus.  This means that the
                        // count of values in a bucket should only go up at the upper limit goes up,
                        // because if you count a value in a specific bucket, by definition, it is
                        // less than the upper limit of the next bucket.
                        //
                        // While most sources should give us buckets that have an "infinity" bucket
                        // -- everything else that didn't fit in the non-infinity-upper-limit buckets
                        // -- we can't be sure, so we calculate that bucket ourselves.  This is why
                        // we make sure to avoid encoding a bucket if its upper limit is already
                        // infinity, so that we don't double report.
                        //
                        // This check will also avoid printing out a bucket whose upper limit is
                        // negative infinity, because that would make no sense.
                        if bucket.upper_limit.is_infinite() {
                            continue;
                        }

                        bucket_count += bucket.count as f64;
                        self.emit_value(
                            timestamp,
                            name,
                            "_bucket",
                            bucket_count,
                            tags,
                            Some(("le", bucket.upper_limit.to_string())),
                        );
                    }
                    self.emit_value(
                        timestamp,
                        name,
                        "_bucket",
                        *count as f64,
                        tags,
                        Some(("le", "+Inf".to_string())),
                    );
                    // OpenMetrics only recommends the `_sum` series, and forbids it for histograms
                    // with negative bucket thresholds, so omitting it is valid -- and truthful,
                    // where emitting a zero would not be.
                    if let Some(sum) = sum {
                        self.emit_value(timestamp, name, "_sum", *sum, tags, None);
                    }
                    self.emit_value(timestamp, name, "_count", *count as f64, tags, None);
                }
                MetricValue::AggregatedSummary {
                    quantiles,
                    count,
                    sum,
                } => {
                    for quantile in quantiles {
                        self.emit_value(
                            timestamp,
                            name,
                            "",
                            quantile.value,
                            tags,
                            Some(("quantile", quantile.quantile.to_string())),
                        );
                    }
                    self.emit_value(timestamp, name, "_sum", *sum, tags, None);
                    self.emit_value(timestamp, name, "_count", *count as f64, tags, None);
                }
                MetricValue::Sketch { sketch } => match sketch {
                    MetricSketch::AgentDDSketch(ddsketch) => {
                        for q in quantiles {
                            let quantile = Quantile {
                                quantile: *q,
                                value: ddsketch.quantile(*q).unwrap_or(0.0),
                            };
                            self.emit_value(
                                timestamp,
                                name,
                                "",
                                quantile.value,
                                tags,
                                Some(("quantile", quantile.quantile.to_string())),
                            );
                        }
                        self.emit_value(
                            timestamp,
                            name,
                            "_sum",
                            ddsketch.sum().unwrap_or(0.0),
                            tags,
                            None,
                        );
                        self.emit_value(
                            timestamp,
                            name,
                            "_count",
                            f64::from(ddsketch.count()),
                            tags,
                            None,
                        );
                    }
                },
                MetricValue::NativeHistogram(histogram) => {
                    self.emit_native_histogram(timestamp, name, tags, histogram);
                }
            }
        }
    }
}

pub(super) struct StringCollector {
    // BTreeMap ensures we get sorted output, which whilst not required is preferable
    processed: BTreeMap<String, String>,
}

impl MetricCollector for StringCollector {
    fn emit_native_histogram(
        &mut self,
        _timestamp_millis: Option<i64>,
        _name: &str,
        _tags: Option<&MetricTags>,
        _histogram: &vector_lib::event::metric::NativeHistogram,
    ) {
        // Native histograms have no representation in text exposition.
    }

    type Output = String;

    fn new() -> Self {
        let processed = BTreeMap::new();
        Self { processed }
    }

    fn should_encode_metric(&self, name: &str, tags: Option<&MetricTags>) -> bool {
        identifiers_have_no_line_breaks(name, tags)
    }

    fn emit_metadata(&mut self, name: &str, fullname: &str, value: &MetricValue) {
        if matches!(value, MetricValue::NativeHistogram(_)) {
            return;
        }
        if let Entry::Vacant(entry) = self.processed.entry(fullname.into()) {
            let header = Self::encode_header(name, entry.key(), value);
            entry.insert(header);
        }
    }

    fn emit_value(
        &mut self,
        timestamp_millis: Option<i64>,
        name: &str,
        suffix: &str,
        value: f64,
        tags: Option<&MetricTags>,
        extra: Option<(&str, String)>,
    ) {
        let result = self
            .processed
            .get_mut(name)
            .expect("metric metadata not encoded");

        result.push_str(name);
        result.push_str(suffix);
        Self::encode_tags(result, tags, extra);
        _ = match timestamp_millis {
            None => writeln!(result, " {value}"),
            Some(timestamp) => writeln!(result, " {value} {timestamp}"),
        };
    }

    fn finish(self) -> String {
        self.processed.into_values().collect()
    }
}

impl StringCollector {
    fn encode_tags(result: &mut String, tags: Option<&MetricTags>, extra: Option<(&str, String)>) {
        match (tags, extra) {
            (None, None) => Ok(()),
            (None, Some(tag)) => write!(result, "{{{}}}", Self::format_tag(tag.0, &tag.1)),
            (Some(tags), ref tag) => {
                let mut parts = tags
                    .iter_single()
                    .map(|(key, value)| Self::format_tag(key, value))
                    .collect::<Vec<_>>();

                if let Some((key, value)) = tag {
                    parts.push(Self::format_tag(key, value));
                }

                parts.sort();
                write!(result, "{{{}}}", parts.join(","))
            }
        }
        .ok();
    }

    fn encode_header(name: &str, fullname: &str, value: &MetricValue) -> String {
        let r#type = prometheus_metric_type(value).as_str();
        let help = Self::escape_help(name);
        format!("# HELP {fullname} {help}\n# TYPE {fullname} {type}\n")
    }

    fn escape_help(help: &str) -> String {
        let mut result = String::with_capacity(help.len());

        for character in help.chars() {
            match character {
                '\\' => result.push_str(r"\\"),
                '\n' => result.push_str(r"\n"),
                character => result.push(character),
            }
        }

        result
    }

    fn format_tag(key: &str, value: &str) -> String {
        // For most tags, this is just `{KEY}="{VALUE}"` so allocate optimistically
        let mut result = String::with_capacity(key.len() + value.len() + 3);
        result.push_str(key);
        result.push_str("=\"");

        for character in value.chars() {
            match character {
                '\\' => result.push_str(r"\\"),
                '"' => result.push_str(r#"\""#),
                '\n' => result.push_str(r"\n"),
                character => result.push(character),
            }
        }

        result.push('"');
        result
    }
}

type Labels = Vec<proto::Label>;

#[derive(Default)]
struct SeriesEntry {
    samples: Vec<proto::Sample>,
    histograms: Vec<proto::Histogram>,
}

pub(super) struct TimeSeries {
    buffer: IndexMap<Labels, SeriesEntry>,
    metadata: IndexMap<String, proto::MetricMetadata>,
    timestamp: Option<i64>,
}

impl TimeSeries {
    fn make_labels(
        tags: Option<&MetricTags>,
        name: &str,
        suffix: &str,
        extra: Option<(&str, String)>,
    ) -> Labels {
        // Each Prometheus metric is grouped by its labels, which
        // contains all the labels from the source metric, plus the name
        // label for the actual metric name. For convenience below, an
        // optional extra tag is added.
        let mut labels = tags.cloned().unwrap_or_default();
        labels.replace(METRIC_NAME_LABEL.into(), [name, suffix].join(""));
        if let Some((name, value)) = extra {
            labels.replace(name.into(), value);
        }

        // Extract the labels into a vec and sort to produce a
        // consistent key for the buffer.
        let mut labels = labels
            .into_iter_single()
            .map(|(name, value)| proto::Label { name, value })
            .collect::<Labels>();
        labels.sort();
        labels
    }

    fn default_timestamp(&mut self) -> i64 {
        *self
            .timestamp
            .get_or_insert_with(|| Utc::now().timestamp_millis())
    }
}

impl MetricCollector for TimeSeries {
    type Output = proto::WriteRequest;

    fn new() -> Self {
        Self {
            buffer: IndexMap::default(),
            metadata: IndexMap::default(),
            timestamp: None,
        }
    }

    fn emit_metadata(&mut self, name: &str, fullname: &str, value: &MetricValue) {
        if !self.metadata.contains_key(name) {
            let r#type = prometheus_metric_type(value);
            let metadata = proto::MetricMetadata {
                r#type: r#type as i32,
                metric_family_name: fullname.into(),
                help: name.into(),
                unit: String::new(),
            };
            self.metadata.insert(name.into(), metadata);
        }
    }

    fn emit_value(
        &mut self,
        timestamp_millis: Option<i64>,
        name: &str,
        suffix: &str,
        value: f64,
        tags: Option<&MetricTags>,
        extra: Option<(&str, String)>,
    ) {
        let timestamp = timestamp_millis.unwrap_or_else(|| self.default_timestamp());
        self.buffer
            .entry(Self::make_labels(tags, name, suffix, extra))
            .or_default()
            .samples
            .push(proto::Sample { value, timestamp });
    }

    fn emit_native_histogram(
        &mut self,
        timestamp_millis: Option<i64>,
        name: &str,
        tags: Option<&MetricTags>,
        histogram: &vector_lib::event::metric::NativeHistogram,
    ) {
        let vector_lib::event::metric::NativeHistogram {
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

        let timestamp = timestamp_millis.unwrap_or_else(|| self.default_timestamp());

        let proto_count = match count {
            NativeHistogramCount::Integer(v) => Count::CountInt(*v),
            NativeHistogramCount::Float(v) => Count::CountFloat(*v),
        };

        let proto_zero_count = match zero_count {
            NativeHistogramCount::Integer(v) => ZeroCount::ZeroCountInt(*v),
            NativeHistogramCount::Float(v) => ZeroCount::ZeroCountFloat(*v),
        };

        let proto_reset_hint = match reset_hint {
            NativeHistogramResetHint::Unknown => ResetHint::Unknown,
            NativeHistogramResetHint::Yes => ResetHint::Yes,
            NativeHistogramResetHint::No => ResetHint::No,
            NativeHistogramResetHint::Gauge => ResetHint::Gauge,
        };

        let (positive_deltas, positive_counts) = match positive_buckets {
            NativeHistogramBuckets::IntegerDeltas(d) => (d.clone(), Vec::new()),
            NativeHistogramBuckets::FloatCounts(c) => (Vec::new(), c.clone()),
        };

        let (negative_deltas, negative_counts) = match negative_buckets {
            NativeHistogramBuckets::IntegerDeltas(d) => (d.clone(), Vec::new()),
            NativeHistogramBuckets::FloatCounts(c) => (Vec::new(), c.clone()),
        };

        let histogram = proto::Histogram {
            count: Some(proto_count),
            sum: *sum,
            schema: *schema,
            zero_threshold: *zero_threshold,
            zero_count: Some(proto_zero_count),
            negative_spans: negative_spans
                .iter()
                .map(|s| proto::BucketSpan {
                    offset: s.offset,
                    length: s.length,
                })
                .collect(),
            negative_deltas,
            negative_counts,
            positive_spans: positive_spans
                .iter()
                .map(|s| proto::BucketSpan {
                    offset: s.offset,
                    length: s.length,
                })
                .collect(),
            positive_deltas,
            positive_counts,
            reset_hint: proto_reset_hint as i32,
            timestamp,
        };

        self.buffer
            .entry(Self::make_labels(tags, name, "", None))
            .or_default()
            .histograms
            .push(histogram);
    }

    fn finish(self) -> proto::WriteRequest {
        let timeseries = self
            .buffer
            .into_iter()
            .map(|(labels, entry)| proto::TimeSeries {
                labels,
                samples: entry.samples,
                histograms: entry.histograms,
            })
            .collect::<Vec<_>>();
        let metadata = self
            .metadata
            .into_iter()
            .map(|(_, metadata)| metadata)
            .collect();
        proto::WriteRequest {
            timeseries,
            metadata,
        }
    }
}

const fn prometheus_metric_type(metric_value: &MetricValue) -> proto::MetricType {
    use proto::MetricType;
    match metric_value {
        MetricValue::Counter { .. } => MetricType::Counter,
        MetricValue::Gauge { .. } | MetricValue::Set { .. } => MetricType::Gauge,
        MetricValue::Distribution {
            statistic: StatisticKind::Histogram,
            ..
        }
        | MetricValue::AggregatedHistogram { .. }
        | MetricValue::NativeHistogram(_) => MetricType::Histogram,
        MetricValue::Distribution {
            statistic: StatisticKind::Summary,
            ..
        }
        | MetricValue::AggregatedSummary { .. }
        | MetricValue::Sketch { .. } => MetricType::Summary,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use chrono::{DateTime, TimeZone, Timelike};
    use indoc::indoc;
    use similar_asserts::assert_eq;
    use vector_lib::{metric_tags, prometheus::parser::parse_text};

    use super::{super::default_summary_quantiles, *};
    use crate::{
        event::metric::{Metric, MetricKind, MetricValue, StatisticKind},
        test_util::stats::VariableHistogram,
    };

    fn encode_one<T: MetricCollector>(
        default_namespace: Option<&str>,
        buckets: &[f64],
        quantiles: &[f64],
        metric: &Metric,
    ) -> T::Output {
        let mut s = T::new();
        s.encode_metric(default_namespace, buckets, quantiles, metric);
        s.finish()
    }

    fn tags() -> MetricTags {
        metric_tags!("code" => "200")
    }

    macro_rules! write_request {
        ( $name:literal, $help:literal, $type:ident
          [ $(
              $suffix:literal @ $timestamp:literal = $svalue:literal
                  [ $( $label:literal => $lvalue:literal ),* ]
          ),* ]
        ) => {
            proto::WriteRequest {
                timeseries: vec![
                    $(
                        proto::TimeSeries {
                            labels: vec![
                                proto::Label {
                                    name: "__name__".into(),
                                    value: format!("{}{}", $name, $suffix),
                                },
                                $(
                                    proto::Label {
                                        name: $label.into(),
                                        value: $lvalue.into(),
                                    },
                                )*
                            ],
                            samples: vec![ proto::Sample {
                                value: $svalue,
                                timestamp: $timestamp,
                            }],
                            histograms: vec![],
                        },
                    )*
                ],
                metadata: vec![proto::MetricMetadata {
                    r#type: proto::metric_metadata::MetricType::$type as i32,
                    metric_family_name: $name.into(),
                    help: $help.into(),
                    unit: "".into(),
                }],
            }
        };
    }

    #[test]
    fn encodes_counter_text() {
        assert_eq!(
            encode_counter::<StringCollector>(),
            indoc! { r#"
                # HELP vector_hits hits
                # TYPE vector_hits counter
                vector_hits{code="200"} 10 1612325106789
            "#}
        );
    }

    #[test]
    fn encodes_counter_request() {
        assert_eq!(
            encode_counter::<TimeSeries>(),
            write_request!("vector_hits", "hits", Counter ["" @ 1_612_325_106_789 = 10.0 ["code" => "200"]])
        );
    }

    fn encode_counter<T: MetricCollector>() -> T::Output {
        let metric = Metric::new(
            "hits".to_owned(),
            MetricKind::Absolute,
            MetricValue::Counter { value: 10.0 },
        )
        .with_tags(Some(tags()))
        .with_timestamp(Some(timestamp()));
        encode_one::<T>(Some("vector"), &[], &[], &metric)
    }

    #[test]
    fn encodes_gauge_text() {
        assert_eq!(
            encode_gauge::<StringCollector>(),
            indoc! { r#"
                # HELP vector_temperature temperature
                # TYPE vector_temperature gauge
                vector_temperature{code="200"} -1.1 1612325106789
            "#}
        );
    }

    #[test]
    fn encodes_gauge_request() {
        assert_eq!(
            encode_gauge::<TimeSeries>(),
            write_request!("vector_temperature", "temperature", Gauge ["" @ 1_612_325_106_789 = -1.1 ["code" => "200"]])
        );
    }

    fn encode_gauge<T: MetricCollector>() -> T::Output {
        let metric = Metric::new(
            "temperature".to_owned(),
            MetricKind::Absolute,
            MetricValue::Gauge { value: -1.1 },
        )
        .with_tags(Some(tags()))
        .with_timestamp(Some(timestamp()));
        encode_one::<T>(Some("vector"), &[], &[], &metric)
    }

    #[test]
    fn encodes_set_text() {
        assert_eq!(
            encode_set::<StringCollector>(),
            indoc! { r"
                # HELP vector_users users
                # TYPE vector_users gauge
                vector_users 1 1612325106789
            "}
        );
    }

    #[test]
    fn encodes_set_request() {
        assert_eq!(
            encode_set::<TimeSeries>(),
            write_request!("vector_users", "users", Gauge [ "" @ 1_612_325_106_789 = 1.0 []])
        );
    }

    fn encode_set<T: MetricCollector>() -> T::Output {
        let metric = Metric::new(
            "users".to_owned(),
            MetricKind::Absolute,
            MetricValue::Set {
                values: vec!["foo".into()].into_iter().collect(),
            },
        )
        .with_timestamp(Some(timestamp()));
        encode_one::<T>(Some("vector"), &[], &[], &metric)
    }

    #[test]
    fn encodes_expired_set_text() {
        assert_eq!(
            encode_expired_set::<StringCollector>(),
            indoc! {r"
                # HELP vector_users users
                # TYPE vector_users gauge
                vector_users 0 1612325106789
            "}
        );
    }

    #[test]
    fn encodes_expired_set_request() {
        assert_eq!(
            encode_expired_set::<TimeSeries>(),
            write_request!("vector_users", "users", Gauge ["" @ 1_612_325_106_789 = 0.0 []])
        );
    }

    fn encode_expired_set<T: MetricCollector>() -> T::Output {
        let metric = Metric::new(
            "users".to_owned(),
            MetricKind::Absolute,
            MetricValue::Set {
                values: BTreeSet::new(),
            },
        )
        .with_timestamp(Some(timestamp()));
        encode_one::<T>(Some("vector"), &[], &[], &metric)
    }

    #[test]
    fn encodes_distribution_text() {
        assert_eq!(
            encode_distribution::<StringCollector>(),
            indoc! {r#"
                # HELP vector_requests requests
                # TYPE vector_requests histogram
                vector_requests_bucket{le="0"} 0 1612325106789
                vector_requests_bucket{le="2.5"} 6 1612325106789
                vector_requests_bucket{le="5"} 8 1612325106789
                vector_requests_bucket{le="+Inf"} 8 1612325106789
                vector_requests_sum 15 1612325106789
                vector_requests_count 8 1612325106789
            "#}
        );
    }

    #[test]
    fn encodes_distribution_request() {
        assert_eq!(
            encode_distribution::<TimeSeries>(),
            write_request!(
                "vector_requests", "requests", Histogram [
                        "_bucket" @ 1_612_325_106_789 = 0.0 ["le" => "0"],
                        "_bucket" @ 1_612_325_106_789 = 6.0 ["le" => "2.5"],
                        "_bucket" @ 1_612_325_106_789 = 8.0 ["le" => "5"],
                        "_bucket" @ 1_612_325_106_789 = 8.0 ["le" => "+Inf"],
                        "_sum" @ 1_612_325_106_789 = 15.0 [],
                        "_count" @ 1_612_325_106_789 = 8.0 []
                ]
            )
        );
    }

    fn encode_distribution<T: MetricCollector>() -> T::Output {
        let metric = Metric::new(
            "requests".to_owned(),
            MetricKind::Absolute,
            MetricValue::Distribution {
                samples: vector_lib::samples![1.0 => 3, 2.0 => 3, 3.0 => 2],
                statistic: StatisticKind::Histogram,
            },
        )
        .with_timestamp(Some(timestamp()));
        encode_one::<T>(Some("vector"), &[0.0, 2.5, 5.0], &[], &metric)
    }

    #[test]
    fn encodes_histogram_text() {
        assert_eq!(
            encode_histogram::<StringCollector>(false),
            indoc! {r#"
                # HELP vector_requests requests
                # TYPE vector_requests histogram
                vector_requests_bucket{le="1"} 1 1612325106789
                vector_requests_bucket{le="2.1"} 3 1612325106789
                vector_requests_bucket{le="3"} 6 1612325106789
                vector_requests_bucket{le="+Inf"} 6 1612325106789
                vector_requests_sum 11.5 1612325106789
                vector_requests_count 6 1612325106789
            "#}
        );
    }

    #[test]
    fn encodes_histogram_request() {
        assert_eq!(
            encode_histogram::<TimeSeries>(false),
            write_request!(
                "vector_requests", "requests", Histogram [
                        "_bucket" @ 1_612_325_106_789 = 1.0 ["le" => "1"],
                        "_bucket" @ 1_612_325_106_789 = 3.0 ["le" => "2.1"],
                        "_bucket" @ 1_612_325_106_789 = 6.0 ["le" => "3"],
                        "_bucket" @ 1_612_325_106_789 = 6.0 ["le" => "+Inf"],
                        "_sum" @ 1_612_325_106_789 = 11.5 [],
                        "_count" @ 1_612_325_106_789 = 6.0 []
                    ]
            )
        );
    }

    #[test]
    fn encodes_histogram_text_with_extra_infinity_bound() {
        assert_eq!(
            encode_histogram::<StringCollector>(true),
            indoc! {r#"
                # HELP vector_requests requests
                # TYPE vector_requests histogram
                vector_requests_bucket{le="1"} 1 1612325106789
                vector_requests_bucket{le="2.1"} 3 1612325106789
                vector_requests_bucket{le="3"} 6 1612325106789
                vector_requests_bucket{le="+Inf"} 6 1612325106789
                vector_requests_sum 11.5 1612325106789
                vector_requests_count 6 1612325106789
            "#}
        );
    }

    #[test]
    fn encodes_histogram_request_with_extra_infinity_bound() {
        assert_eq!(
            encode_histogram::<TimeSeries>(true),
            write_request!(
                "vector_requests", "requests", Histogram [
                        "_bucket" @ 1_612_325_106_789 = 1.0 ["le" => "1"],
                        "_bucket" @ 1_612_325_106_789 = 3.0 ["le" => "2.1"],
                        "_bucket" @ 1_612_325_106_789 = 6.0 ["le" => "3"],
                        "_bucket" @ 1_612_325_106_789 = 6.0 ["le" => "+Inf"],
                        "_sum" @ 1_612_325_106_789 = 11.5 [],
                        "_count" @ 1_612_325_106_789 = 6.0 []
                    ]
            )
        );
    }

    /// `OpenMetrics` makes the `_sum` series recommended rather than required, and forbids it for
    /// histograms with negative bucket thresholds, so a histogram that reports no sum must omit the
    /// series rather than publish a zero that readers cannot tell from a measurement.
    #[test]
    fn encodes_histogram_without_sum_text() {
        assert_eq!(
            encode_histogram_without_sum::<StringCollector>(),
            indoc! {r#"
                # HELP vector_requests requests
                # TYPE vector_requests histogram
                vector_requests_bucket{le="1"} 1 1612325106789
                vector_requests_bucket{le="2.1"} 3 1612325106789
                vector_requests_bucket{le="3"} 6 1612325106789
                vector_requests_bucket{le="+Inf"} 6 1612325106789
                vector_requests_count 6 1612325106789
            "#}
        );
    }

    #[test]
    fn encodes_histogram_without_sum_request() {
        assert_eq!(
            encode_histogram_without_sum::<TimeSeries>(),
            write_request!(
                "vector_requests", "requests", Histogram [
                        "_bucket" @ 1_612_325_106_789 = 1.0 ["le" => "1"],
                        "_bucket" @ 1_612_325_106_789 = 3.0 ["le" => "2.1"],
                        "_bucket" @ 1_612_325_106_789 = 6.0 ["le" => "3"],
                        "_bucket" @ 1_612_325_106_789 = 6.0 ["le" => "+Inf"],
                        "_count" @ 1_612_325_106_789 = 6.0 []
                    ]
            )
        );
    }

    fn encode_histogram_without_sum<T: MetricCollector>() -> T::Output {
        let mut histogram = VariableHistogram::new(&[1.0, 2.1, 3.0][..]);
        histogram.record_many(&[0.4, 2.0, 1.75, 2.6, 2.25, 2.5][..]);

        let metric = Metric::new(
            "requests".to_owned(),
            MetricKind::Absolute,
            MetricValue::AggregatedHistogram {
                buckets: histogram.buckets(),
                count: histogram.count(),
                sum: None,
            },
        )
        .with_timestamp(Some(timestamp()));
        encode_one::<T>(Some("vector"), &[], &[], &metric)
    }

    fn encode_histogram<T: MetricCollector>(add_inf_bound: bool) -> T::Output {
        let bounds = if add_inf_bound {
            &[1.0, 2.1, 3.0, f64::INFINITY][..]
        } else {
            &[1.0, 2.1, 3.0][..]
        };

        let mut histogram = VariableHistogram::new(bounds);
        histogram.record_many(&[0.4, 2.0, 1.75, 2.6, 2.25, 2.5][..]);

        let metric = Metric::new(
            "requests".to_owned(),
            MetricKind::Absolute,
            MetricValue::AggregatedHistogram {
                buckets: histogram.buckets(),
                count: histogram.count(),
                sum: Some(histogram.sum()),
            },
        )
        .with_timestamp(Some(timestamp()));
        encode_one::<T>(Some("vector"), &[], &[], &metric)
    }

    #[test]
    fn encodes_summary_text() {
        assert_eq!(
            encode_summary::<StringCollector>(),
            indoc! {r#"# HELP ns_requests requests
                # TYPE ns_requests summary
                ns_requests{code="200",quantile="0.01"} 1.5 1612325106789
                ns_requests{code="200",quantile="0.5"} 2 1612325106789
                ns_requests{code="200",quantile="0.99"} 3 1612325106789
                ns_requests_sum{code="200"} 12 1612325106789
                ns_requests_count{code="200"} 6 1612325106789
            "#}
        );
    }

    #[test]
    fn encodes_summary_request() {
        assert_eq!(
            encode_summary::<TimeSeries>(),
            write_request!(
                "ns_requests", "requests", Summary [
                    "" @ 1_612_325_106_789 = 1.5 ["code" => "200", "quantile" => "0.01"],
                    "" @ 1_612_325_106_789 = 2.0 ["code" => "200", "quantile" => "0.5"],
                    "" @ 1_612_325_106_789 = 3.0 ["code" => "200", "quantile" => "0.99"],
                    "_sum" @ 1_612_325_106_789 = 12.0 ["code" => "200"],
                    "_count" @ 1_612_325_106_789 = 6.0 ["code" => "200"]
                ]
            )
        );
    }

    fn encode_summary<T: MetricCollector>() -> T::Output {
        let metric = Metric::new(
            "requests".to_owned(),
            MetricKind::Absolute,
            MetricValue::AggregatedSummary {
                quantiles: vector_lib::quantiles![0.01 => 1.5, 0.5 => 2.0, 0.99 => 3.0],
                count: 6,
                sum: 12.0,
            },
        )
        .with_tags(Some(tags()))
        .with_timestamp(Some(timestamp()));
        encode_one::<T>(Some("ns"), &[], &[], &metric)
    }

    #[test]
    fn encodes_distribution_summary_text() {
        assert_eq!(
            encode_distribution_summary::<StringCollector>(),
            indoc! {r#"
                # HELP ns_requests requests
                # TYPE ns_requests summary
                ns_requests{code="200",quantile="0.5"} 2 1612325106789
                ns_requests{code="200",quantile="0.75"} 2 1612325106789
                ns_requests{code="200",quantile="0.9"} 3 1612325106789
                ns_requests{code="200",quantile="0.95"} 3 1612325106789
                ns_requests{code="200",quantile="0.99"} 3 1612325106789
                ns_requests_sum{code="200"} 15 1612325106789
                ns_requests_count{code="200"} 8 1612325106789
                ns_requests_min{code="200"} 1 1612325106789
                ns_requests_max{code="200"} 3 1612325106789
                ns_requests_avg{code="200"} 1.875 1612325106789
            "#}
        );
    }

    #[test]
    fn encodes_distribution_summary_request() {
        assert_eq!(
            encode_distribution_summary::<TimeSeries>(),
            write_request!(
                "ns_requests", "requests", Summary [
                    "" @ 1_612_325_106_789 = 2.0 ["code" => "200", "quantile" => "0.5"],
                    "" @ 1_612_325_106_789 = 2.0 ["code" => "200", "quantile" => "0.75"],
                    "" @ 1_612_325_106_789 = 3.0 ["code" => "200", "quantile" => "0.9"],
                    "" @ 1_612_325_106_789 = 3.0 ["code" => "200", "quantile" => "0.95"],
                    "" @ 1_612_325_106_789 = 3.0 ["code" => "200", "quantile" => "0.99"],
                    "_sum" @ 1_612_325_106_789 = 15.0 ["code" => "200"],
                    "_count" @ 1_612_325_106_789 = 8.0 ["code" => "200"],
                    "_min" @ 1_612_325_106_789 = 1.0 ["code" => "200"],
                    "_max" @ 1_612_325_106_789 = 3.0 ["code" => "200"],
                    "_avg" @ 1_612_325_106_789 = 1.875 ["code" => "200"]
                ]
            )
        );
    }

    fn encode_distribution_summary<T: MetricCollector>() -> T::Output {
        let metric = Metric::new(
            "requests".to_owned(),
            MetricKind::Absolute,
            MetricValue::Distribution {
                samples: vector_lib::samples![1.0 => 3, 2.0 => 3, 3.0 => 2],
                statistic: StatisticKind::Summary,
            },
        )
        .with_tags(Some(tags()))
        .with_timestamp(Some(timestamp()));
        encode_one::<T>(Some("ns"), &[], &default_summary_quantiles(), &metric)
    }

    #[test]
    fn encodes_timestamp_text() {
        assert_eq!(
            encode_timestamp::<StringCollector>(),
            indoc! {r"
                # HELP temperature temperature
                # TYPE temperature counter
                temperature 2 1612325106789
            "}
        );
    }

    #[test]
    fn encodes_timestamp_request() {
        assert_eq!(
            encode_timestamp::<TimeSeries>(),
            write_request!("temperature", "temperature", Counter ["" @ 1_612_325_106_789 = 2.0 []])
        );
    }

    fn encode_timestamp<T: MetricCollector>() -> T::Output {
        let metric = Metric::new(
            "temperature".to_owned(),
            MetricKind::Absolute,
            MetricValue::Counter { value: 2.0 },
        )
        .with_timestamp(Some(timestamp()));
        encode_one::<T>(None, &[], &[], &metric)
    }

    #[test]
    fn adds_timestamp_request() {
        let now = Utc::now().timestamp_millis();
        let metric = Metric::new(
            "something".to_owned(),
            MetricKind::Absolute,
            MetricValue::Gauge { value: 1.0 },
        );
        let encoded = encode_one::<TimeSeries>(None, &[], &[], &metric);
        assert!(encoded.timeseries[0].samples[0].timestamp >= now);
    }

    fn timestamp() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2021, 2, 3, 4, 5, 6)
            .single()
            .and_then(|t| t.with_nanosecond(789 * 1_000_000))
            .expect("invalid timestamp")
    }

    #[test]
    fn escapes_tags_text() {
        let tags = metric_tags!(
            "code" => "200",
            "line" => "first\nsecond",
            "quoted" => r#"host"1""#,
            "path" => r"c:\Windows",
        );
        let metric = Metric::new(
            "something".to_owned(),
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        )
        .with_tags(Some(tags));
        let encoded = encode_one::<StringCollector>(None, &[], &[], &metric);
        assert_eq!(
            encoded,
            indoc! {r#"
                # HELP something something
                # TYPE something counter
                something{code="200",line="first\nsecond",path="c:\\Windows",quoted="host\"1\""} 1
            "#}
        );
        parse_text(&encoded).unwrap();
    }

    #[test]
    fn rejects_metric_name_and_namespace_line_breaks_text() {
        for (default_namespace, name) in [
            (None, "invalid_metric\nname"),
            (None, "invalid_metric\rname"),
            (Some("invalid\nnamespace"), "valid_metric"),
            (Some("invalid\rnamespace"), "valid_metric"),
        ] {
            let metric = Metric::new(
                name.to_owned(),
                MetricKind::Absolute,
                MetricValue::Counter { value: 1.0 },
            );
            let encoded = encode_one::<StringCollector>(default_namespace, &[], &[], &metric);
            assert_eq!(encoded, "");
            parse_text(&encoded).unwrap();
        }
    }

    #[test]
    fn rejects_tag_name_line_breaks_text() {
        for key in ["invalid_tag\nname", "invalid_tag\rname"] {
            let mut tags = MetricTags::default();
            tags.replace(key.to_owned(), "value".to_owned());
            let metric = Metric::new(
                "valid_metric".to_owned(),
                MetricKind::Absolute,
                MetricValue::Counter { value: 1.0 },
            )
            .with_tags(Some(tags));
            let encoded = encode_one::<StringCollector>(None, &[], &[], &metric);
            assert_eq!(encoded, "");
            parse_text(&encoded).unwrap();
        }
    }

    #[test]
    fn rejected_metric_name_does_not_collide_text() {
        let invalid = Metric::new(
            "requests\ncount".to_owned(),
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        );
        let valid = Metric::new(
            "requests_count".to_owned(),
            MetricKind::Absolute,
            MetricValue::Gauge { value: 2.0 },
        );
        let mut collector = StringCollector::new();
        collector.encode_metric(None, &[], &[], &invalid);
        collector.encode_metric(None, &[], &[], &valid);
        let encoded = collector.finish();
        assert_eq!(
            encoded,
            indoc! {r"
                # HELP requests_count requests_count
                # TYPE requests_count gauge
                requests_count 2
            "}
        );
        parse_text(&encoded).unwrap();
    }

    #[test]
    fn escapes_help_text() {
        assert_eq!(
            StringCollector::escape_help("line\npath\\name"),
            r"line\npath\\name"
        );
    }

    /// According to the [spec](https://github.com/OpenObservability/OpenMetrics/blob/main/specification/OpenMetrics.md?plain=1#L115)
    ///
    /// > Label names MUST be unique within a LabelSet.
    ///
    /// Prometheus itself will reject the metric with an error. Largely to remain backward
    /// compatible with older versions of Vector, we only publish the last tag in the list.
    #[test]
    fn encodes_duplicate_tags() {
        let tags = metric_tags!(
            "code" => "200",
            "code" => "success",
        );
        let metric = Metric::new(
            "something".to_owned(),
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        )
        .with_tags(Some(tags));
        let encoded = encode_one::<StringCollector>(None, &[], &[], &metric);
        assert_eq!(
            encoded,
            indoc! {r#"
                # HELP something something
                # TYPE something counter
                something{code="success"} 1
            "#}
        );
    }
}
