//! OTLP base-2 exponential histograms for nonnegative durations.

use std::{
    collections::VecDeque,
    sync::{Arc, LazyLock},
    time::Duration,
};

use vector_core::event::{EventMetadata, Metric, MetricKind, MetricValue, metric::Bucket, proto};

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
            min: f64::INFINITY,
            max: 0.0,
        }
    }

    /// Record one duration, keeping the number of buckets within the limit.
    pub fn observe(&mut self, duration: Duration) {
        let seconds = duration.as_secs_f64();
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
        let slot = index.abs_diff(self.offset) as usize;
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
            let target = i.midpoint(parity);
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

    /// Keep adaptive counts separate from the fixed boundaries used for
    /// cross-flush aggregation. The explicit snapshot guards against edits.
    pub fn attach(self, metadata: &mut EventMetadata, buckets: &[Bucket], sum: f64) {
        metadata.set_duration_histogram(Arc::new(proto::DurationHistogram {
            scale: if self.counts.is_empty() {
                0
            } else {
                self.scale
            },
            offset: self.offset,
            positive: self.counts.into(),
            zero_count: self.zero_count,
            min: self.min.min(self.max),
            max: self.max,
            sum,
            explicit_buckets: buckets
                .iter()
                .map(|b| proto::HistogramBucket3 {
                    upper_limit: b.upper_limit,
                    count: b.count,
                })
                .collect(),
        }));
    }
}

/// An empty marker shares a single allocation for all explicit durations.
pub fn mark_seconds(metadata: &mut EventMetadata) {
    static SECONDS: LazyLock<Arc<proto::DurationHistogram>> = LazyLock::new(Arc::default);
    metadata.set_duration_histogram(Arc::clone(&SECONDS));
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
    // The snapshot describes one increment. A cumulative series must use
    // fixed buckets from its first observation, even while the totals match.
    if metric.kind() != MetricKind::Incremental {
        return None;
    }
    let MetricValue::AggregatedHistogram {
        buckets,
        count,
        sum: Some(sum),
    } = metric.value()
    else {
        return None;
    };
    let hint = metric.metadata().duration_histogram()?;
    if hint.explicit_buckets.is_empty()
        || hint.explicit_buckets.len() != buckets.len()
        || hint
            .explicit_buckets
            .iter()
            .zip(buckets)
            .any(|(original, current)| {
                original.upper_limit.to_bits() != current.upper_limit.to_bits()
                    || original.count != current.count
            })
        || !sum.is_finite()
        || *sum < hint.max
        || hint.sum.to_bits() != sum.to_bits()
        || !(-10..=MAX_SCALE).contains(&hint.scale)
        || hint.positive.len() > *SIZE_RANGE.end()
        || !hint.min.is_finite()
        || !hint.max.is_finite()
        || hint.min < 0.0
        || hint.min > hint.max
        || (hint.min == 0.0) != (hint.zero_count > 0)
    {
        return None;
    }
    // Native protobuf inputs may carry externally supplied metadata.
    let observed = hint
        .positive
        .iter()
        .try_fold(hint.zero_count, |n, &v| n.checked_add(v))?;
    if observed != *count
        || buckets
            .iter()
            .try_fold(0_u64, |n, b| n.checked_add(b.count))?
            != *count
    {
        return None;
    }
    if hint.positive.is_empty() {
        if hint.max != 0.0 || hint.offset != 0 || hint.scale != 0 || *sum != 0.0 {
            return None;
        }
    } else {
        let last = hint
            .offset
            .checked_add(i32::try_from(hint.positive.len() - 1).ok()?)?;
        if hint.positive.first() == Some(&0)
            || hint.positive.last() == Some(&0)
            || hint.max <= 0.0
            || bucket_index(hint.max, hint.scale) != last
            || (hint.min > 0.0 && bucket_index(hint.min, hint.scale) != hint.offset)
        {
            return None;
        }
    }
    Some(ExponentialHistogramDataPoint {
        count: *count,
        sum: Some(*sum),
        scale: hint.scale,
        zero_count: hint.zero_count,
        positive: Some(Buckets {
            offset: hint.offset,
            bucket_counts: hint.positive.clone(),
        }),
        negative: Some(Buckets::default()),
        min: Some(hint.min),
        max: Some(hint.max),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inconsistent_duration_sum_cannot_bypass_explicit_validation() {
        use vector_core::event::MetricKind;

        let mut histogram = DurationHistogram::new(32);
        histogram.observe(Duration::from_secs(2));
        let buckets = vec![Bucket {
            upper_limit: 2.0,
            count: 1,
        }];
        let mut metadata = EventMetadata::default();
        histogram.attach(&mut metadata, &buckets, -1.0);
        let metric = Metric::new_with_metadata(
            "duration",
            MetricKind::Incremental,
            MetricValue::AggregatedHistogram {
                buckets,
                count: 1,
                sum: Some(-1.0),
            },
            metadata,
        );
        assert!(data_point(&metric).is_none());
    }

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
                assert!(histogram.counts.len() <= limit);
                assert_eq!(histogram.zero_count, 1);
                let bounds: Vec<_> = (histogram.offset..)
                    .take(histogram.counts.len())
                    .map(|index| upper_bound(index, histogram.scale))
                    .collect();
                assert!(bounds.windows(2).all(|b| b[0] < b[1]));
                let mut expected = vec![0_u64; bounds.len()];
                for sample in samples.iter().filter(|s| !s.is_zero()) {
                    let seconds = sample.as_secs_f64();
                    let i = bounds.partition_point(|b| *b < seconds);
                    expected[i] += 1;
                }
                let actual: Vec<_> = histogram.counts.into();
                assert_eq!(actual, expected);
            }
        }
    }
}
