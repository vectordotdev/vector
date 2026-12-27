//! OTLP base-2 exponential histograms for nonnegative durations.

use std::{collections::VecDeque, time::Duration};

use vector_core::event::{EventMetadata, Metric, MetricValue, metric::Bucket};
use vrl::value::Value;

use crate::proto::metrics::v1::{
    ExponentialHistogramDataPoint, exponential_histogram_data_point::Buckets,
};

/// Supported limits for the number of contiguous positive buckets.
pub const SIZE_RANGE: std::ops::RangeInclusive<usize> = 2..=16_384;
const MAX_SCALE: i32 = 20;

/// An adaptive histogram whose observations are seconds. The first positive
/// observation starts at maximum resolution. Each downscale merges adjacent
/// buckets, without retaining individual observations.
#[derive(Debug)]
pub struct DurationHistogram {
    limit: usize,
    scale: i32,
    offset: i32,
    counts: VecDeque<u64>,
    zero_count: u64,
    sum: f64,
    min: f64,
    max: f64,
}

impl DurationHistogram {
    /// Allocate on demand. At least two buckets are needed for values on
    /// opposite sides of one second, regardless of scale.
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self {
            limit: limit.clamp(*SIZE_RANGE.start(), *SIZE_RANGE.end()),
            scale: MAX_SCALE,
            offset: 0,
            counts: VecDeque::new(),
            zero_count: 0,
            sum: 0.0,
            min: f64::INFINITY,
            max: 0.0,
        }
    }

    /// Record one duration, keeping the number of buckets within the limit.
    pub fn observe(&mut self, duration: Duration) {
        let seconds = duration.as_secs_f64();
        self.sum += seconds;
        self.min = self.min.min(seconds);
        self.max = self.max.max(seconds);
        if duration.is_zero() {
            self.zero_count += 1;
            return;
        }

        let mut index = bucket_index(seconds, self.scale);
        if self.counts.is_empty() {
            self.offset = index;
        }
        while self.width_with(index) > self.limit {
            self.downscale();
            index >>= 1;
        }
        while index < self.offset {
            self.counts.push_front(0);
            self.offset -= 1;
        }
        let slot = usize::try_from(index - self.offset).expect("index is at or above offset");
        if slot >= self.counts.len() {
            self.counts.resize(slot + 1, 0);
        }
        self.counts[slot] += 1;
    }

    fn width_with(&self, index: i32) -> usize {
        let distance = self.offset.abs_diff(index) as usize;
        if index < self.offset {
            self.counts.len() + distance
        } else {
            self.counts.len().max(distance + 1)
        }
    }

    fn downscale(&mut self) {
        // Arithmetic right shift rounds negative indices toward minus infinity.
        // An odd starting offset leaves the first bucket unpaired.
        let parity = usize::from(self.offset & 1 != 0);
        let mut length = 0;
        for i in 0..self.counts.len() {
            let target = (i + parity) / 2;
            let count = self.counts[i];
            if target == length {
                self.counts[target] = count;
                length += 1;
            } else {
                self.counts[target] += count;
            }
        }
        self.counts.truncate(length);
        self.offset >>= 1;
        self.scale -= 1;
    }

    /// Materialize ordinary Vector buckets for all sinks. Keep the layout in
    /// event metadata so the OTLP encoder can recover the original scale and
    /// offset without rounding logarithms or duplicating bucket counts.
    #[must_use]
    pub fn into_value(self, metadata: &mut EventMetadata) -> MetricValue {
        let scale = if self.counts.is_empty() {
            0
        } else {
            self.scale
        };
        let mut buckets = Vec::with_capacity(self.counts.len() + 1);
        buckets.push(Bucket {
            upper_limit: 0.0,
            count: self.zero_count,
        });
        let mut count = self.zero_count;
        for (i, observations) in self.counts.into_iter().enumerate() {
            let index = self.offset + i32::try_from(i).expect("bounded histogram size");
            buckets.push(Bucket {
                upper_limit: upper_bound(index, scale),
                count: observations,
            });
            count += observations;
        }
        if let Ok(total) = i64::try_from(count) {
            let hint = vrl::objectmap! {
                "scale" => i64::from(scale),
                "offset" => i64::from(self.offset),
                "count" => total,
                "min" => Value::from_f64_or_zero(self.min.min(self.max)),
                "max" => Value::from_f64_or_zero(self.max),
                "sum" => Value::from_f64_or_zero(self.sum),
            };
            metadata.value_mut().insert(
                vrl::path!("vector", "otlp_duration_histogram"),
                Value::Object(hint),
            );
        }
        MetricValue::AggregatedHistogram {
            buckets,
            count,
            sum: Some(self.sum),
        }
    }
}

fn upper_bound(index: i32, scale: i32) -> f64 {
    ((f64::from(index) + 1.0) * 2.0_f64.powi(-scale)).exp2()
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "Nonzero durations span 1 ns to Duration::MAX, well within i32 at scale 20"
)]
fn bucket_index(seconds: f64, scale: i32) -> i32 {
    // OTLP buckets are lower-exclusive and upper-inclusive, including powers of two.
    let index = (seconds.log2() * 2.0_f64.powi(scale)).ceil() as i32 - 1;
    if seconds > upper_bound(index, scale) {
        index + 1
    } else if seconds <= upper_bound(index - 1, scale) {
        index - 1
    } else {
        index
    }
}

/// Metadata can outlive a transform that edits the value. Fall back to the
/// ordinary histogram encoder unless the complete layout and totals still fit.
pub(super) fn data_point(metric: &Metric) -> Option<ExponentialHistogramDataPoint> {
    let MetricValue::AggregatedHistogram {
        buckets,
        count,
        sum: Some(sum),
    } = metric.value()
    else {
        return None;
    };
    let hint = metric
        .metadata()
        .value()
        .get(vrl::path!("vector", "otlp_duration_histogram"))?
        .as_object()?;
    let scale = i32::try_from(hint.get("scale")?.as_integer()?).ok()?;
    let offset = i32::try_from(hint.get("offset")?.as_integer()?).ok()?;
    let min = hint.get("min")?.as_float()?.into_inner();
    let max = hint.get("max")?.as_float()?.into_inner();
    let (zero, positive) = buckets.split_first()?;
    if !(-10..=MAX_SCALE).contains(&scale)
        || positive.len() > *SIZE_RANGE.end()
        || zero.upper_limit != 0.0
        || !max.is_finite()
        || min < 0.0
        || min > max
        || hint.get("count")?.as_integer()? != i64::try_from(*count).ok()?
        || hint.get("sum")?.as_float()?.into_inner().to_bits() != sum.to_bits()
    {
        return None;
    }
    let mut observed = zero.count;
    for (i, bucket) in positive.iter().enumerate() {
        let index = offset.checked_add(i32::try_from(i).ok()?)?;
        let expected = upper_bound(index, scale);
        if !expected.is_finite()
            || expected <= 0.0
            || bucket.upper_limit.to_bits() != expected.to_bits()
        {
            return None;
        }
        observed = observed.checked_add(bucket.count)?;
    }
    if observed != *count {
        return None;
    }
    Some(ExponentialHistogramDataPoint {
        count: *count,
        sum: Some(*sum),
        scale,
        zero_count: zero.count,
        positive: Some(Buckets {
            offset,
            bucket_counts: positive.iter().map(|b| b.count).collect(),
        }),
        negative: Some(Buckets::default()),
        min: Some(min),
        max: Some(max),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_downscaling_preserves_each_observation() {
        // Grow the range in both directions, then insert inside the range.
        // Re-count original samples against the final explicit bounds, without
        // using the exponential index calculation to build expected counts.
        let mut samples = vec![Duration::ZERO, Duration::from_secs(1)];
        for exponent in 0..=29 {
            samples.push(Duration::from_nanos(1_000_000_000 >> exponent));
            samples.push(Duration::from_secs(1 << exponent));
        }
        for i in 1..=512 {
            samples.push(Duration::from_micros(i * i * i));
        }

        for limit in [2, 3, 7, 32, 160, 1024, 16_384] {
            for _ in 0..2 {
                let mut histogram = DurationHistogram::new(limit);
                samples.reverse();
                for &sample in &samples {
                    histogram.observe(sample);
                }
                let MetricValue::AggregatedHistogram { buckets, count, .. } =
                    histogram.into_value(&mut EventMetadata::default())
                else {
                    panic!("expected a histogram");
                };
                assert_eq!(count, u64::try_from(samples.len()).unwrap());
                assert!(buckets.len() <= limit + 1);
                assert!(buckets.windows(2).all(|p| p[0].upper_limit < p[1].upper_limit));
                let mut expected = vec![0_u64; buckets.len()];
                for sample in &samples {
                    let seconds = sample.as_secs_f64();
                    let i = buckets.partition_point(|b| b.upper_limit < seconds);
                    expected[i] += 1;
                }
                let actual: Vec<_> = buckets.iter().map(|b| b.count).collect();
                assert_eq!(actual, expected);
            }
        }
    }
}
