use core::fmt;
use std::collections::BTreeSet;

use serde::{Deserialize, Deserializer, de::Error as _};
use vector_common::byte_size_of::ByteSizeOf;
use vector_config::configurable_component;

use super::{samples_to_buckets, write_list, write_word};
use crate::{float_eq, metrics::AgentDDSketch, opt_float_eq};

/// Metric value.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(rename_all = "snake_case")]
/// Container for the actual value of a metric.
pub enum MetricValue {
    /// A cumulative numerical value that can only increase or be reset to zero.
    Counter {
        /// The value of the counter.
        value: f64,
    },

    /// A single numerical value that can arbitrarily go up and down.
    Gauge {
        /// The value of the gauge.
        value: f64,
    },

    /// A set of (unordered) unique values for a key.
    Set {
        /// The values in the set.
        values: BTreeSet<String>,
    },

    /// A set of observations without any aggregation or sampling.
    Distribution {
        /// The observed values within this distribution.
        samples: Vec<Sample>,

        /// The type of statistics to derive for this distribution.
        statistic: StatisticKind,
    },

    /// A set of observations which are counted into buckets.
    ///
    /// It also contains the total count of all observations, and their sum where the source reported
    /// one, to allow calculating the mean.
    AggregatedHistogram {
        /// The buckets within this histogram.
        buckets: Vec<Bucket>,

        /// The total number of observations contained within this histogram.
        count: u64,

        /// The sum of all observations contained within this histogram.
        ///
        /// Optional, because not every source reports one: OTLP makes the histogram sum optional,
        /// and `OpenMetrics` only recommends the `_sum` series -- forbidding it outright for
        /// histograms with negative bucket thresholds. A histogram without a sum is a legitimate
        /// input rather than an error, and consumers must not substitute zero for it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sum: Option<f64>,
    },

    /// A set of observations which are represented by quantiles.
    ///
    /// Each quantile contains the upper value of the quantile (0 <= φ <= 1). It also contains the total count of all
    /// observations and their sum to allow calculating the mean.
    AggregatedSummary {
        /// The quantiles measured from this summary.
        quantiles: Vec<Quantile>,

        /// The total number of observations contained within this summary.
        count: u64,

        /// The sum of all observations contained within this histogram.
        sum: f64,
    },

    /// A data structure that can answer questions about the cumulative distribution of the contained samples in
    /// space-efficient way.
    ///
    /// Sketches represent the data in a way that queries over it have bounded error guarantees without needing to hold
    /// every single sample in memory. They are also, typically, able to be merged with other sketches of the same type
    /// such that client-side _and_ server-side aggregation can be accomplished without loss of accuracy in the queries.
    Sketch { sketch: MetricSketch },
    /// A Prometheus-style native (exponential) histogram.
    ///
    /// Native histograms use exponential bucket boundaries determined by a `schema` parameter, allowing for high
    /// resolution at low cost. Unlike `AggregatedHistogram` which uses fixed bucket boundaries, native histograms use
    /// sparse buckets indexed by integer keys, where adjacent buckets grow by a factor of `2^(2^-schema)`.
    ///
    /// See <https://prometheus.io/docs/specs/native_histograms/> for details.
    NativeHistogram(Box<NativeHistogram>),
}

impl MetricValue {
    /// Returns `true` if the value is empty.
    ///
    /// Emptiness is dictated by whether or not the value has any samples or measurements present. Consequently, scalar
    /// values (counter, gauge) are never considered empty.
    pub fn is_empty(&self) -> bool {
        match self {
            MetricValue::Counter { .. } | MetricValue::Gauge { .. } => false,
            MetricValue::Set { values } => values.is_empty(),
            MetricValue::Distribution { samples, .. } => samples.is_empty(),
            MetricValue::AggregatedSummary { count, .. }
            | MetricValue::AggregatedHistogram { count, .. } => *count == 0,
            MetricValue::Sketch { sketch } => sketch.is_empty(),
            MetricValue::NativeHistogram(histogram) => histogram.count.as_f64() == 0.0,
        }
    }

    /// Gets the name of this value as a string.
    ///
    /// This maps to the name of the enum variant itself.
    pub fn as_name(&self) -> &'static str {
        match self {
            Self::Counter { .. } => "counter",
            Self::Gauge { .. } => "gauge",
            Self::Set { .. } => "set",
            Self::Distribution { .. } => "distribution",
            Self::AggregatedHistogram { .. } => "aggregated histogram",
            Self::AggregatedSummary { .. } => "aggregated summary",
            Self::Sketch { sketch } => sketch.as_name(),
            Self::NativeHistogram(_) => "native histogram",
        }
    }

    /// Converts a distribution to an aggregated histogram.
    ///
    /// Histogram bucket bounds are based on `buckets`, where the value is the upper bound of the bucket.  Samples will
    /// be thus be ordered in a "less than" fashion: if the given sample is less than or equal to a given bucket's upper
    /// bound, it will be counted towards that bucket at the given sample rate.
    ///
    /// If this value is not a distribution, then `None` is returned.  Otherwise,
    /// `Some(MetricValue::AggregatedHistogram)` is returned.
    pub fn distribution_to_agg_histogram(&self, buckets: &[f64]) -> Option<MetricValue> {
        match self {
            MetricValue::Distribution { samples, .. } => {
                let (buckets, count, sum) = samples_to_buckets(samples, buckets);

                Some(MetricValue::AggregatedHistogram {
                    buckets,
                    count,
                    sum: Some(sum),
                })
            }
            _ => None,
        }
    }

    /// Converts a distribution to a sketch.
    ///
    /// This conversion specifically use the `AgentDDSketch` sketch variant, in the default configuration that matches
    /// the Datadog Agent, parameter-wise.
    ///
    /// If this value is not a distribution, then `None` is returned.  Otherwise, `Some(MetricValue::Sketch)` is
    /// returned.
    pub fn distribution_to_sketch(&self) -> Option<MetricValue> {
        match self {
            MetricValue::Distribution { samples, .. } => {
                let mut sketch = AgentDDSketch::with_agent_defaults();
                for sample in samples {
                    sketch.insert_n(sample.value, sample.rate);
                }

                Some(MetricValue::Sketch {
                    sketch: MetricSketch::AgentDDSketch(sketch),
                })
            }
            _ => None,
        }
    }

    /// Zeroes out all the values contained in this value.
    ///
    /// This keeps all the bucket/value vectors for the histogram and summary metric types intact while zeroing the
    /// counts. Distribution metrics are emptied of all their values.
    pub fn zero(&mut self) {
        match self {
            Self::Counter { value } | Self::Gauge { value } => *value = 0.0,
            Self::Set { values } => values.clear(),
            Self::Distribution { samples, .. } => samples.clear(),
            Self::AggregatedHistogram {
                buckets,
                count,
                sum,
            } => {
                for bucket in buckets {
                    bucket.count = 0;
                }
                *count = 0;
                // Zeroing the observations says nothing about whether the source reports a sum, so a
                // histogram that never had one must not acquire one here.
                *sum = sum.map(|_| 0.0);
            }
            Self::AggregatedSummary {
                quantiles,
                sum,
                count,
            } => {
                for quantile in quantiles {
                    quantile.value = 0.0;
                }
                *count = 0;
                *sum = 0.0;
            }
            Self::Sketch { sketch } => match sketch {
                MetricSketch::AgentDDSketch(ddsketch) => {
                    ddsketch.clear();
                }
            },
            Self::NativeHistogram(histogram) => {
                let NativeHistogram {
                    count,
                    sum,
                    zero_count,
                    positive_spans,
                    positive_buckets,
                    negative_spans,
                    negative_buckets,
                    ..
                } = histogram.as_mut();
                count.zero();
                *sum = 0.0;
                zero_count.zero();
                positive_spans.clear();
                positive_buckets.clear();
                negative_spans.clear();
                negative_buckets.clear();
            }
        }
    }

    /// Adds another value to this one.
    ///
    /// If the other value is not the same type, or if they are but their defining characteristics of the value are
    /// different (i.e. aggregated histograms with different bucket layouts), then `false` is returned.  Otherwise,
    /// `true` is returned.
    #[must_use]
    pub fn add(&mut self, other: &Self) -> bool {
        match (self, other) {
            (Self::Counter { value }, Self::Counter { value: value2 })
            | (Self::Gauge { value }, Self::Gauge { value: value2 }) => {
                *value += value2;
                true
            }
            (Self::Set { values }, Self::Set { values: values2 }) => {
                values.extend(values2.iter().map(Into::into));
                true
            }
            (
                Self::Distribution {
                    samples,
                    statistic: statistic_a,
                },
                Self::Distribution {
                    samples: samples2,
                    statistic: statistic_b,
                },
            ) if statistic_a == statistic_b => {
                samples.extend_from_slice(samples2);
                true
            }
            (
                Self::AggregatedHistogram {
                    buckets,
                    count,
                    sum,
                },
                Self::AggregatedHistogram {
                    buckets: buckets2,
                    count: count2,
                    sum: sum2,
                },
            ) if buckets.len() == buckets2.len()
                && buckets
                    .iter()
                    .zip(buckets2.iter())
                    .all(|(b1, b2)| b1.upper_limit == b2.upper_limit) =>
            {
                for (b1, b2) in buckets.iter_mut().zip(buckets2) {
                    b1.count += b2.count;
                }
                // A histogram with no observations sums to zero whether or not it reports a sum, so
                // only a non-empty side without one makes the total unknown. Treating that one as
                // zero would silently under-report the total.
                *sum = match (*sum, *sum2) {
                    (Some(s1), Some(s2)) => Some(s1 + s2),
                    (None, s2) if *count == 0 => s2,
                    (s1, None) if *count2 == 0 => s1,
                    _ => None,
                };
                *count += count2;
                true
            }
            (Self::Sketch { sketch }, Self::Sketch { sketch: sketch2 }) => {
                match (sketch, sketch2) {
                    (
                        MetricSketch::AgentDDSketch(ddsketch),
                        MetricSketch::AgentDDSketch(ddsketch2),
                    ) => ddsketch.merge(ddsketch2).is_ok(),
                }
            }
            _ => false,
        }
    }

    /// Subtracts another value from this one.
    ///
    /// If the other value is not the same type, or if they are but their defining characteristics of the value are
    /// different (i.e. aggregated histograms with different bucket layouts), then `false` is returned.  Otherwise,
    /// `true` is returned.
    #[must_use]
    pub fn subtract(&mut self, other: &Self) -> bool {
        match (self, other) {
            // Counters are monotonic, they should _never_ go backwards unless reset to 0 due to
            // process restart, etc.  Thus, being able to generate negative deltas would violate
            // that.  Whether a counter is reset to 0, or if it incorrectly warps to a previous
            // value, it doesn't matter: we're going to reinitialize it.
            (Self::Counter { value }, Self::Counter { value: value2 }) if *value >= *value2 => {
                *value -= value2;
                true
            }
            (Self::Gauge { value }, Self::Gauge { value: value2 }) => {
                *value -= value2;
                true
            }
            (Self::Set { values }, Self::Set { values: values2 }) => {
                for item in values2 {
                    values.remove(item);
                }
                true
            }
            (
                Self::Distribution {
                    samples,
                    statistic: statistic_a,
                },
                Self::Distribution {
                    samples: samples2,
                    statistic: statistic_b,
                },
            ) if statistic_a == statistic_b => {
                // This is an ugly algorithm, but the use of a HashSet or equivalent is complicated by neither Hash nor
                // Eq being implemented for the f64 part of Sample.
                //
                // TODO: This logic does not work if a value is repeated within a distribution. For example, if the
                // current distribution is [1, 2, 3, 1, 2, 3] and the previous distribution is [1, 2, 3], this would
                // yield a result of [].
                //
                // The only reasonable way we could provide subtraction, I believe, is if we required the ordering to
                // stay the same, such that we would just take the samples from the non-overlapping region as the delta.
                // In the above example: length of samples from `other` would be 3, so delta would be
                // `self.samples[3..]`.
                *samples = samples
                    .iter()
                    .copied()
                    .filter(|sample| samples2.iter().all(|sample2| sample != sample2))
                    .collect();
                true
            }
            // Aggregated histograms, at least in Prometheus, are also typically monotonic in terms of growth.
            // Subtracting them in reverse -- e.g.. subtracting a newer one with more values from an older one with
            // fewer values -- would not make sense, since buckets should never be able to have negative counts... and
            // it's not clear that a saturating subtraction is technically correct either.  Instead, we avoid having to
            // make that decision, and simply force the metric to be reinitialized.
            //
            // We also check that each individual bucket count is >= the corresponding count in the
            // other histogram, since bucket value redistribution (e.g., after a source restart or
            // cache eviction) can cause individual buckets to have lower counts even when the total
            // count is higher. Failing here leads to the metric being reinitialized.
            (
                Self::AggregatedHistogram {
                    buckets,
                    count,
                    sum,
                },
                Self::AggregatedHistogram {
                    buckets: buckets2,
                    count: count2,
                    sum: sum2,
                },
            ) if *count >= *count2
                && buckets.len() == buckets2.len()
                && buckets
                    .iter()
                    .zip(buckets2.iter())
                    .all(|(b1, b2)| b1.upper_limit == b2.upper_limit && b1.count >= b2.count) =>
            {
                for (b1, b2) in buckets.iter_mut().zip(buckets2) {
                    b1.count -= b2.count;
                }
                // As in `add`, a delta against an unknown quantity is unknown, unless that quantity is
                // an empty baseline and so sums to zero. This matters for the absolute-to-incremental
                // conversion feeding sketch-based sinks: the sketch conversion needs to see an absent
                // sum to know it must estimate one.
                *sum = match (*sum, *sum2) {
                    (Some(s1), Some(s2)) => Some(s1 - s2),
                    (s1, None) if *count2 == 0 => s1,
                    _ => None,
                };
                *count -= count2;
                true
            }
            _ => false,
        }
    }
}

impl ByteSizeOf for MetricValue {
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::Counter { .. } | Self::Gauge { .. } => 0,
            Self::Set { values } => values.allocated_bytes(),
            Self::Distribution { samples, .. } => samples.allocated_bytes(),
            Self::AggregatedHistogram { buckets, .. } => buckets.allocated_bytes(),
            Self::AggregatedSummary { quantiles, .. } => quantiles.allocated_bytes(),
            Self::Sketch { sketch } => sketch.allocated_bytes(),
            Self::NativeHistogram(histogram) => {
                std::mem::size_of::<NativeHistogram>() + histogram.allocated_bytes()
            }
        }
    }
}

impl PartialEq for MetricValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Counter { value: l_value }, Self::Counter { value: r_value })
            | (Self::Gauge { value: l_value }, Self::Gauge { value: r_value }) => {
                float_eq(*l_value, *r_value)
            }
            (Self::Set { values: l_values }, Self::Set { values: r_values }) => {
                l_values == r_values
            }
            (
                Self::Distribution {
                    samples: l_samples,
                    statistic: l_statistic,
                },
                Self::Distribution {
                    samples: r_samples,
                    statistic: r_statistic,
                },
            ) => l_samples == r_samples && l_statistic == r_statistic,
            (
                Self::AggregatedHistogram {
                    buckets: l_buckets,
                    count: l_count,
                    sum: l_sum,
                },
                Self::AggregatedHistogram {
                    buckets: r_buckets,
                    count: r_count,
                    sum: r_sum,
                },
            ) => l_buckets == r_buckets && l_count == r_count && opt_float_eq(*l_sum, *r_sum),
            (
                Self::AggregatedSummary {
                    quantiles: l_quantiles,
                    count: l_count,
                    sum: l_sum,
                },
                Self::AggregatedSummary {
                    quantiles: r_quantiles,
                    count: r_count,
                    sum: r_sum,
                },
            ) => l_quantiles == r_quantiles && l_count == r_count && float_eq(*l_sum, *r_sum),
            (Self::Sketch { sketch: l_sketch }, Self::Sketch { sketch: r_sketch }) => {
                l_sketch == r_sketch
            }
            (Self::NativeHistogram(left), Self::NativeHistogram(right)) => left == right,
            _ => false,
        }
    }
}

impl fmt::Display for MetricValue {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self {
            MetricValue::Counter { value } | MetricValue::Gauge { value } => {
                write!(fmt, "{value}")
            }
            MetricValue::Set { values } => {
                write_list(fmt, " ", values.iter(), |fmt, value| write_word(fmt, value))
            }
            MetricValue::Distribution { samples, statistic } => {
                write!(
                    fmt,
                    "{} ",
                    match statistic {
                        StatisticKind::Histogram => "histogram",
                        StatisticKind::Summary => "summary",
                    }
                )?;
                write_list(fmt, " ", samples, |fmt, sample| {
                    write!(fmt, "{}@{}", sample.rate, sample.value)
                })
            }
            MetricValue::AggregatedHistogram {
                buckets,
                count,
                sum,
            } => {
                write!(fmt, "count={count} ")?;
                // A histogram that reports no sum has no `sum=` to show, rather than a sum of zero.
                if let Some(sum) = sum {
                    write!(fmt, "sum={sum} ")?;
                }
                write_list(fmt, " ", buckets, |fmt, bucket| {
                    write!(fmt, "{}@{}", bucket.count, bucket.upper_limit)
                })
            }
            MetricValue::AggregatedSummary {
                quantiles,
                count,
                sum,
            } => {
                write!(fmt, "count={count} sum={sum} ")?;
                write_list(fmt, " ", quantiles, |fmt, quantile| {
                    write!(fmt, "{}@{}", quantile.quantile, quantile.value)
                })
            }
            MetricValue::Sketch { sketch } => {
                let quantiles = [0.5, 0.75, 0.9, 0.99]
                    .iter()
                    .map(|q| Quantile {
                        quantile: *q,
                        value: 0.0,
                    })
                    .collect::<Vec<_>>();

                match sketch {
                    MetricSketch::AgentDDSketch(ddsketch) => {
                        write!(
                            fmt,
                            "count={} sum={:?} min={:?} max={:?} avg={:?} ",
                            ddsketch.count(),
                            ddsketch.sum(),
                            ddsketch.min(),
                            ddsketch.max(),
                            ddsketch.avg()
                        )?;
                        write_list(fmt, " ", quantiles, |fmt, q| {
                            write!(
                                fmt,
                                "{}={:?}",
                                q.to_percentile_string(),
                                ddsketch.quantile(q.quantile)
                            )
                        })
                    }
                }
            }
            MetricValue::NativeHistogram(histogram) => {
                let NativeHistogram {
                    count,
                    sum,
                    schema,
                    zero_threshold,
                    zero_count,
                    positive_buckets,
                    negative_buckets,
                    ..
                } = histogram.as_ref();
                write!(
                    fmt,
                    "count={} sum={} schema={} zero_threshold={} zero_count={} pos_buckets={} neg_buckets={}",
                    count.as_f64(),
                    sum,
                    schema,
                    zero_threshold,
                    zero_count.as_f64(),
                    positive_buckets.len(),
                    negative_buckets.len(),
                )
            }
        }
    }
}

impl From<AgentDDSketch> for MetricValue {
    fn from(ddsketch: AgentDDSketch) -> Self {
        MetricValue::Sketch {
            sketch: MetricSketch::AgentDDSketch(ddsketch),
        }
    }
}

// Converts to the name of the metric's type, such as `aggregated histogram`, the same name VRL
// reads at `.type`. VRL reads the value itself under the field for its type, such as
// `.aggregated_histogram`.
impl From<MetricValue> for vrl::value::Value {
    fn from(value: MetricValue) -> Self {
        value.as_name().into()
    }
}

/// Type of statistics to generate for a distribution.
#[configurable_component]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd)]
#[serde(rename_all = "snake_case")]
pub enum StatisticKind {
    /// A histogram representation.
    Histogram,

    /// Corresponds to Datadog's Distribution Metric
    /// <https://docs.datadoghq.com/developers/metrics/types/?tab=distribution#definition>
    Summary,
}

/// A generalized metrics sketch.
#[configurable_component]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MetricSketch {
    /// [DDSketch][ddsketch] implementation based on the [Datadog Agent][ddagent].
    ///
    /// While `DDSketch` has open-source implementations based on the white paper, the version used in
    /// the Datadog Agent itself is subtly different. This version is suitable for sending directly
    /// to Datadog's sketch ingest endpoint.
    ///
    /// [ddsketch]: https://www.vldb.org/pvldb/vol12/p2195-masson.pdf
    /// [ddagent]: https://github.com/DataDog/datadog-agent
    AgentDDSketch(AgentDDSketch),
}

impl MetricSketch {
    /// Returns `true` if the sketch is empty.
    pub fn is_empty(&self) -> bool {
        match self {
            MetricSketch::AgentDDSketch(ddsketch) => ddsketch.is_empty(),
        }
    }

    /// Gets the name of the sketch as a string.
    ///
    /// This maps to the name of the enum variant itself.
    pub fn as_name(&self) -> &'static str {
        match self {
            Self::AgentDDSketch(_) => "agent dd sketch",
        }
    }
}

impl ByteSizeOf for MetricSketch {
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::AgentDDSketch(ddsketch) => ddsketch.allocated_bytes(),
        }
    }
}

// Converts to the name of the sketch's type, such as `agent dd sketch`. VRL reads the statistics
// of a sketch under `.sketch`.
impl From<MetricSketch> for vrl::value::Value {
    fn from(value: MetricSketch) -> Self {
        value.as_name().into()
    }
}

/// A single observation.
#[configurable_component]
#[derive(Clone, Copy, Debug)]
pub struct Sample {
    /// The value of the observation.
    pub value: f64,

    /// The rate at which the value was observed.
    pub rate: u32,
}

impl PartialEq for Sample {
    fn eq(&self, other: &Self) -> bool {
        self.rate == other.rate && float_eq(self.value, other.value)
    }
}

impl ByteSizeOf for Sample {
    fn allocated_bytes(&self) -> usize {
        0
    }
}

/// A histogram bucket.
///
/// Histogram buckets represent the `count` of observations where the value of the observations does
/// not exceed the specified `upper_limit`.
#[configurable_component]
#[derive(Clone, Copy, Debug)]
#[serde(from = "BucketRepr", into = "BucketRepr")]
pub struct Bucket {
    /// The upper limit of values in the bucket.
    pub upper_limit: f64,

    /// The number of values tracked in this bucket.
    pub count: u64,
}

/// Histogram bucket representation, including special floating-point bounds.
#[configurable_component]
struct BucketRepr {
    /// The upper limit of values in the bucket.
    upper_limit: BucketBound,
    /// The number of values tracked in this bucket.
    count: u64,
}

/// A finite bucket boundary or a special floating-point value.
#[configurable_component]
#[serde(untagged)]
enum BucketBound {
    /// A finite numeric boundary.
    Number(f64),
    /// An infinite or NaN boundary, represented as a string.
    Special(SpecialBucketBound),
}

/// String representations of non-finite bucket boundaries.
#[configurable_component(no_deser)]
enum SpecialBucketBound {
    /// Positive infinity.
    #[serde(rename = "inf")]
    Infinity,
    /// Negative infinity.
    #[serde(rename = "-inf")]
    NegativeInfinity,
    /// Not a number.
    #[serde(rename = "NaN")]
    Nan,
}

// Unit enums also accept single-key objects by default, but bucket bounds only accept strings.
impl<'de> Deserialize<'de> for SpecialBucketBound {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match String::deserialize(deserializer)?.as_str() {
            "inf" => Ok(Self::Infinity),
            "-inf" => Ok(Self::NegativeInfinity),
            "NaN" => Ok(Self::Nan),
            value => Err(D::Error::unknown_variant(value, &["inf", "-inf", "NaN"])),
        }
    }
}

impl From<BucketRepr> for Bucket {
    fn from(input: BucketRepr) -> Self {
        let upper_limit = match input.upper_limit {
            BucketBound::Number(value) => value,
            BucketBound::Special(SpecialBucketBound::Infinity) => f64::INFINITY,
            BucketBound::Special(SpecialBucketBound::NegativeInfinity) => f64::NEG_INFINITY,
            BucketBound::Special(SpecialBucketBound::Nan) => f64::NAN,
        };
        Self {
            upper_limit,
            count: input.count,
        }
    }
}

impl From<Bucket> for BucketRepr {
    fn from(bucket: Bucket) -> Self {
        let upper_limit = if bucket.upper_limit.is_nan() {
            BucketBound::Special(SpecialBucketBound::Nan)
        } else if bucket.upper_limit == f64::INFINITY {
            BucketBound::Special(SpecialBucketBound::Infinity)
        } else if bucket.upper_limit == f64::NEG_INFINITY {
            BucketBound::Special(SpecialBucketBound::NegativeInfinity)
        } else {
            BucketBound::Number(bucket.upper_limit)
        };
        Self {
            upper_limit,
            count: bucket.count,
        }
    }
}

impl PartialEq for Bucket {
    fn eq(&self, other: &Self) -> bool {
        self.count == other.count && float_eq(self.upper_limit, other.upper_limit)
    }
}

impl ByteSizeOf for Bucket {
    fn allocated_bytes(&self) -> usize {
        0
    }
}

/// A single quantile observation.
///
/// Quantiles themselves are "cut points dividing the range of a probability distribution into
/// continuous intervals with equal probabilities". [[1][quantiles_wikipedia]].
///
/// We use quantiles to measure the value along these probability distributions for representing
/// client-side aggregations of distributions, which represent a collection of observations over a
/// specific time window.
///
/// In general, we typically use the term "quantile" to represent the concept of _percentiles_,
/// which deal with whole integers -- 0, 1, 2, .., 99, 100 -- even though quantiles are
/// floating-point numbers and can represent higher-precision cut points, such as 0.9999, or the
/// 99.99th percentile.
///
/// [quantiles_wikipedia]: https://en.wikipedia.org/wiki/Quantile
#[configurable_component]
#[derive(Clone, Copy, Debug)]
pub struct Quantile {
    /// The value of the quantile.
    ///
    /// This value must be between 0.0 and 1.0, inclusive.
    pub quantile: f64,

    /// The estimated value of the given quantile within the probability distribution.
    pub value: f64,
}

impl PartialEq for Quantile {
    fn eq(&self, other: &Self) -> bool {
        float_eq(self.quantile, other.quantile) && float_eq(self.value, other.value)
    }
}

impl Quantile {
    /// Renders this quantile as a string, scaled to be a percentile.
    ///
    /// Up to four significant digits are maintained, but the resulting string will be without a decimal point.
    ///
    /// For example, a quantile of 0.25, which represents a percentile of 25, will be rendered as "25" and a quantile of
    /// 0.9999, which represents a percentile of 99.99, will be rendered as "9999". A quantile of 0.99999, which
    /// represents a percentile of 99.999, would also be rendered as "9999", though.
    pub fn to_percentile_string(&self) -> String {
        let clamped = self.quantile.clamp(0.0, 1.0) * 100.0;
        clamped
            .to_string()
            .chars()
            .take(5)
            .filter(|c| *c != '.')
            .collect()
    }

    /// Renders this quantile as a string.
    ///
    /// Up to four significant digits are maintained.
    ///
    /// For example, a quantile of 0.25 will be rendered as "0.25", and a quantile of 0.9999 will be rendered as
    /// "0.9999", but a quantile of 0.99999 will be rendered as "0.9999".
    pub fn to_quantile_string(&self) -> String {
        let clamped = self.quantile.clamp(0.0, 1.0);
        clamped.to_string().chars().take(6).collect()
    }
}

impl ByteSizeOf for Quantile {
    fn allocated_bytes(&self) -> usize {
        0
    }
}

/// Count type for native histograms.
///
/// The encoding is independent of counter/gauge semantics, which are carried by the reset hint.
#[configurable_component]
#[derive(Clone, Copy, Debug)]
#[serde(rename_all = "snake_case")]
pub enum NativeHistogramCount {
    /// Integer count value.
    Integer(u64),

    /// Floating-point count value.
    Float(f64),
}

impl NativeHistogramCount {
    /// Returns this count as a floating point value.
    #[must_use]
    pub fn as_f64(&self) -> f64 {
        match self {
            // The loss of precision here is acceptable for display/summary purposes.
            #[allow(clippy::cast_precision_loss)]
            Self::Integer(v) => *v as f64,
            Self::Float(v) => *v,
        }
    }

    /// Returns `true` if the count represents a float-type histogram.
    #[must_use]
    pub const fn is_float(&self) -> bool {
        matches!(self, Self::Float(_))
    }

    /// Resets the count to zero while preserving the integer/float variant.
    pub const fn zero(&mut self) {
        *self = match self {
            Self::Integer(_) => Self::Integer(0),
            Self::Float(_) => Self::Float(0.0),
        };
    }
}

impl PartialEq for NativeHistogramCount {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Integer(a), Self::Integer(b)) => a == b,
            (Self::Float(a), Self::Float(b)) => float_eq(*a, *b),
            _ => false,
        }
    }
}

impl Default for NativeHistogramCount {
    fn default() -> Self {
        Self::Integer(0)
    }
}

impl ByteSizeOf for NativeHistogramCount {
    fn allocated_bytes(&self) -> usize {
        0
    }
}

/// A span of consecutive populated buckets in a native histogram.
///
/// Native histograms use a sparse representation: rather than storing every bucket, only non-empty ranges ("spans") are
/// stored. A span indicates where a run of consecutive buckets begins and how long it is.
#[configurable_component]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeHistogramSpan {
    /// Gap in bucket indices from the previous span (or from zero for the first span).
    pub offset: i32,

    /// Number of consecutive buckets in this span.
    pub length: u32,
}

impl ByteSizeOf for NativeHistogramSpan {
    fn allocated_bytes(&self) -> usize {
        0
    }
}

/// Bucket counts for native histograms.
///
/// Integer histograms store bucket counts as deltas from the previous bucket (first value is absolute), enabling
/// efficient encoding. Float histograms store absolute bucket counts directly.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(rename_all = "snake_case")]
pub enum NativeHistogramBuckets {
    /// Delta-encoded integer bucket counts.
    ///
    /// The first value is the absolute count of the first bucket; subsequent values are the delta from the previous
    /// bucket's count.
    IntegerDeltas(Vec<i64>),

    /// Absolute floating-point bucket counts.
    FloatCounts(Vec<f64>),
}

impl NativeHistogramBuckets {
    /// Returns the number of buckets represented.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::IntegerDeltas(v) => v.len(),
            Self::FloatCounts(v) => v.len(),
        }
    }

    /// Returns `true` if there are no buckets.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Clears all bucket counts while preserving the integer/float variant.
    pub fn clear(&mut self) {
        match self {
            Self::IntegerDeltas(v) => v.clear(),
            Self::FloatCounts(v) => v.clear(),
        }
    }
}

impl PartialEq for NativeHistogramBuckets {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::IntegerDeltas(a), Self::IntegerDeltas(b)) => a == b,
            (Self::FloatCounts(a), Self::FloatCounts(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(x, y)| float_eq(*x, *y))
            }
            _ => false,
        }
    }
}

impl Default for NativeHistogramBuckets {
    fn default() -> Self {
        Self::IntegerDeltas(Vec::new())
    }
}

impl ByteSizeOf for NativeHistogramBuckets {
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::IntegerDeltas(v) => v.allocated_bytes(),
            Self::FloatCounts(v) => v.allocated_bytes(),
        }
    }
}

/// Reset hint for native histograms, indicating whether the histogram was reset.
#[configurable_component]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NativeHistogramResetHint {
    /// No hint; receiver should detect resets from the data.
    #[default]
    Unknown,

    /// This histogram is the first after a reset (or the very first observation).
    Yes,

    /// This histogram is known not to be the first after a reset.
    No,

    /// This histogram is a gauge histogram (no reset semantics).
    Gauge,
}

impl ByteSizeOf for NativeHistogramResetHint {
    fn allocated_bytes(&self) -> usize {
        0
    }
}

/// A sparse exponential histogram carried by Prometheus Remote Write v1.
#[configurable_component]
#[derive(Clone, Debug)]
pub struct NativeHistogram {
    /// The total number of observations.
    ///
    /// May use integer or floating-point encoding, independently of the reset hint.
    pub count: NativeHistogramCount,

    /// The sum of all observations.
    pub sum: f64,

    /// The resolution parameter.
    ///
    /// Valid values are from -4 to 8 for standard exponential schemas. Higher values give finer resolution.
    /// Bucket boundaries are at `(2^(2^-schema))^n` for positive buckets.
    pub schema: i32,

    /// The width of the "zero bucket".
    ///
    /// Observations in `[-zero_threshold, zero_threshold]` are counted in the zero bucket rather than in positive
    /// or negative exponential buckets.
    pub zero_threshold: f64,

    /// Count of observations in the zero bucket.
    pub zero_count: NativeHistogramCount,

    /// Spans of populated positive buckets.
    pub positive_spans: Vec<NativeHistogramSpan>,

    /// Bucket values for positive buckets.
    ///
    /// For integer counts, these are deltas from the previous bucket (first is absolute). For float counts, these
    /// are absolute values. The interpretation depends on the `count` type.
    pub positive_buckets: NativeHistogramBuckets,

    /// Spans of populated negative buckets.
    pub negative_spans: Vec<NativeHistogramSpan>,

    /// Bucket values for negative buckets.
    ///
    /// For integer counts, these are deltas from the previous bucket (first is absolute). For float counts, these
    /// are absolute values. The interpretation depends on the `count` type.
    pub negative_buckets: NativeHistogramBuckets,

    /// Hint about whether this represents a counter reset.
    pub reset_hint: NativeHistogramResetHint,
}

impl ByteSizeOf for NativeHistogram {
    fn allocated_bytes(&self) -> usize {
        self.positive_spans.allocated_bytes()
            + self.negative_spans.allocated_bytes()
            + self.positive_buckets.allocated_bytes()
            + self.negative_buckets.allocated_bytes()
    }
}

impl PartialEq for NativeHistogram {
    fn eq(&self, other: &Self) -> bool {
        self.count == other.count
            && float_eq(self.sum, other.sum)
            && self.schema == other.schema
            && float_eq(self.zero_threshold, other.zero_threshold)
            && self.zero_count == other.zero_count
            && self.positive_spans == other.positive_spans
            && self.positive_buckets == other.positive_buckets
            && self.negative_spans == other.negative_spans
            && self.negative_buckets == other.negative_buckets
            && self.reset_hint == other.reset_hint
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use vector_config::schema::generate_root_schema;

    use super::*;

    #[test]
    fn native_histogram_count_zero_preserves_encoding() {
        for (mut count, expected) in [
            (
                NativeHistogramCount::Integer(5),
                NativeHistogramCount::Integer(0),
            ),
            (
                NativeHistogramCount::Float(0.5),
                NativeHistogramCount::Float(0.0),
            ),
        ] {
            count.zero();
            assert_eq!(count, expected);
        }
    }

    #[test]
    fn bucket_schema_matches_supported_bounds() {
        let schema = serde_json::to_value(generate_root_schema::<Bucket>().unwrap()).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        for bound in [
            json!(1),
            json!(-1),
            json!(1.5),
            json!("inf"),
            json!("-inf"),
            json!("NaN"),
        ] {
            let input = json!({"upper_limit": bound, "count": 5});
            validator.validate(&input).unwrap();
            let bucket: Bucket = serde_json::from_value(input).unwrap();
            let encoded = serde_json::to_value(bucket).unwrap();
            validator.validate(&encoded).unwrap();
            let decoded: Bucket = serde_json::from_value(encoded).unwrap();
            assert_eq!(bucket, decoded);
        }
        for bound in [
            json!("Infinity"),
            json!("nan"),
            json!("1.5"),
            json!(true),
            json!(null),
            json!({"inf": null}),
            json!({"-inf": null}),
            json!({"NaN": null}),
        ] {
            let input = json!({"upper_limit": bound, "count": 5});
            assert!(!validator.is_valid(&input), "schema accepted {input}");
            assert!(
                serde_json::from_value::<Bucket>(input.clone()).is_err(),
                "deserializer accepted {input}"
            );
        }
    }

    #[test]
    fn bucket_upper_limit_deserializes_integer() {
        // JSON integers (e.g. 1) must deserialize into Bucket.upper_limit as f64.
        let bucket: Bucket = serde_json::from_str(r#"{"upper_limit": 1, "count": 5}"#).unwrap();
        assert_eq!(bucket.upper_limit, 1.0_f64);
        assert_eq!(bucket.count, 5);
    }

    #[test]
    fn bucket_upper_limit_deserializes_negative_integer() {
        let bucket: Bucket = serde_json::from_str(r#"{"upper_limit": -1, "count": 0}"#).unwrap();
        assert_eq!(bucket.upper_limit, -1.0_f64);
    }

    #[test]
    fn bucket_upper_limit_deserializes_float() {
        let bucket: Bucket = serde_json::from_str(r#"{"upper_limit": 1.5, "count": 3}"#).unwrap();
        assert_eq!(bucket.upper_limit, 1.5_f64);
    }

    #[test]
    fn bucket_upper_limit_deserializes_special_strings() {
        let inf: Bucket = serde_json::from_str(r#"{"upper_limit": "inf", "count": 0}"#).unwrap();
        assert!(inf.upper_limit.is_infinite() && inf.upper_limit > 0.0);

        let neg_inf: Bucket =
            serde_json::from_str(r#"{"upper_limit": "-inf", "count": 0}"#).unwrap();
        assert!(neg_inf.upper_limit.is_infinite() && neg_inf.upper_limit < 0.0);

        let nan: Bucket = serde_json::from_str(r#"{"upper_limit": "NaN", "count": 0}"#).unwrap();
        assert!(nan.upper_limit.is_nan());
    }
}
