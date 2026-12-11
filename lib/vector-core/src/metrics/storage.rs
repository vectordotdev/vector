use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};

use metrics::{HistogramFn, atomics::AtomicU64};
use metrics_util::registry::Storage;
use vector_common::atomic::AtomicF64;

use crate::event::{MetricValue, metric::Bucket};

pub(super) struct VectorStorage;

impl<K> Storage<K> for VectorStorage {
    type Counter = Arc<AtomicU64>;
    type Gauge = Arc<AtomicF64>;
    type Histogram = Arc<Histogram>;

    fn counter(&self, _: &K) -> Self::Counter {
        Arc::new(AtomicU64::new(0))
    }

    fn gauge(&self, _: &K) -> Self::Gauge {
        Arc::new(AtomicF64::new(0.0))
    }

    fn histogram(&self, _: &K) -> Self::Histogram {
        Arc::new(Histogram::new())
    }
}

#[derive(Debug)]
pub(super) struct Histogram {
    buckets: Box<[(f64, AtomicU32); 31]>,
    count: AtomicU64,
    sum: AtomicF64,
}

impl Histogram {
    const MIN_BUCKET: f64 = 1.0 / (1 << 12) as f64; // f64::powi() is not const yet
    const MIN_BUCKET_EXP: f64 = -12.0;
    const BUCKETS: usize = 31;

    pub(crate) fn new() -> Self {
        // Box to avoid having this large array inline to the structure, blowing
        // out cache coherence.
        //
        // The sequence here is based on powers of two. Other sequences are more
        // suitable for different distributions but since our present use case
        // is mostly non-negative and measures both small latencies and larger
        // counts (such as events per request) we cluster around but never quite
        // get to zero with an increasingly coarse long-tail. This also lets us
        // find the right bucket to record into using simple constant-time math
        // operations instead of a loop-and-compare construct.
        let buckets = Box::new([
            (2.0f64.powi(-12), AtomicU32::new(0)),
            (2.0f64.powi(-11), AtomicU32::new(0)),
            (2.0f64.powi(-10), AtomicU32::new(0)),
            (2.0f64.powi(-9), AtomicU32::new(0)),
            (2.0f64.powi(-8), AtomicU32::new(0)),
            (2.0f64.powi(-7), AtomicU32::new(0)),
            (2.0f64.powi(-6), AtomicU32::new(0)),
            (2.0f64.powi(-5), AtomicU32::new(0)),
            (2.0f64.powi(-4), AtomicU32::new(0)),
            (2.0f64.powi(-3), AtomicU32::new(0)),
            (2.0f64.powi(-2), AtomicU32::new(0)),
            (2.0f64.powi(-1), AtomicU32::new(0)),
            (2.0f64.powi(0), AtomicU32::new(0)),
            (2.0f64.powi(1), AtomicU32::new(0)),
            (2.0f64.powi(2), AtomicU32::new(0)),
            (2.0f64.powi(3), AtomicU32::new(0)),
            (2.0f64.powi(4), AtomicU32::new(0)),
            (2.0f64.powi(5), AtomicU32::new(0)),
            (2.0f64.powi(6), AtomicU32::new(0)),
            (2.0f64.powi(7), AtomicU32::new(0)),
            (2.0f64.powi(8), AtomicU32::new(0)),
            (2.0f64.powi(9), AtomicU32::new(0)),
            (2.0f64.powi(10), AtomicU32::new(0)),
            (2.0f64.powi(11), AtomicU32::new(0)),
            (2.0f64.powi(12), AtomicU32::new(0)),
            (2.0f64.powi(13), AtomicU32::new(0)),
            (2.0f64.powi(14), AtomicU32::new(0)),
            (2.0f64.powi(15), AtomicU32::new(0)),
            (2.0f64.powi(16), AtomicU32::new(0)),
            (2.0f64.powi(17), AtomicU32::new(0)),
            (f64::INFINITY, AtomicU32::new(0)),
        ]);
        Self {
            buckets,
            count: AtomicU64::new(0),
            sum: AtomicF64::new(0.0),
        }
    }

    pub(self) fn bucket_index(value: f64) -> usize {
        // The buckets are all powers of two, so compute the ceiling of the log_2 of the
        // value. Apply a lower bound to prevent zero or negative values from blowing up the log.
        let log = value.max(Self::MIN_BUCKET).log2().ceil();
        // Offset it based on the minimum bucket's exponent. The result will be non-negative thanks
        // to the `.max` above, so we can coerce it directly to `usize`.
        // The log will always be smaller than `usize`.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let index = (log - Self::MIN_BUCKET_EXP) as usize;
        // Now bound the value for values larger than the largest bucket.
        index.min(Self::BUCKETS - 1)
    }

    pub(super) fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    pub(super) fn sum(&self) -> f64 {
        self.sum.load(Ordering::Relaxed)
    }

    fn buckets(&self) -> Vec<Bucket> {
        self.buckets
            .iter()
            .map(|(upper_limit, count)| Bucket {
                upper_limit: *upper_limit,
                count: u64::from(count.load(Ordering::Relaxed)),
            })
            .collect()
    }

    pub(super) fn make_metric(&self) -> MetricValue {
        MetricValue::AggregatedHistogram {
            buckets: self.buckets(),
            count: self.count(),
            // Vector's own histograms accumulate their sum as observations arrive, so it is always
            // known.
            sum: Some(self.sum()),
        }
    }
}

impl HistogramFn for Histogram {
    fn record(&self, value: f64) {
        let index = Self::bucket_index(value);
        self.buckets[index].1.fetch_add(1, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum
            .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |cur| cur + value);
    }
}

#[cfg(test)]
mod test {
    use metrics::HistogramFn;
    use quickcheck::{QuickCheck, TestResult};

    use super::Histogram;

    // Adapted from https://users.rust-lang.org/t/assert-eq-for-float-numbers/7034/4?u=blt
    fn nearly_equal(a: f64, b: f64) -> bool {
        let abs_a = a.abs();
        let abs_b = b.abs();
        let diff = (a - b).abs();

        if a == b {
            // Handle infinities.
            true
        } else if a == 0.0 || b == 0.0 || diff < f64::MIN_POSITIVE {
            // One of a or b is zero (or both are extremely close to it,) use absolute error.
            diff < (f64::EPSILON * f64::MIN_POSITIVE)
        } else {
            // Use relative error.
            (diff / f64::min(abs_a + abs_b, f64::MAX)) < f64::EPSILON
        }
    }

    #[test]
    fn large_values_land_in_finite_buckets() {
        let sut = Histogram::new();

        let index = Histogram::bucket_index(5016.0);
        assert_eq!(sut.buckets[index].0, 8192.0);

        let index = Histogram::bucket_index(131_072.0);
        assert_eq!(sut.buckets[index].0, 131_072.0);

        let index = Histogram::bucket_index(131_073.0);
        assert_eq!(index, Histogram::BUCKETS - 1);
        assert!(sut.buckets[index].0.is_infinite());
    }

    #[test]
    #[allow(clippy::needless_pass_by_value)] // `&[T]` does not implement `Arbitrary`
    fn histogram() {
        fn inner(values: Vec<f64>) -> TestResult {
            let sut = Histogram::new();
            let mut model_count: u64 = 0;
            let mut model_sum: f64 = 0.0;

            for value in values {
                if value.is_infinite() || value.is_nan() {
                    continue;
                }

                let index = Histogram::bucket_index(value);
                assert!(
                    value <= sut.buckets[index].0,
                    "Value {value} is not less than the upper limit {}.",
                    sut.buckets[index].0
                );
                if index > 0 {
                    assert!(
                        value > sut.buckets[index - 1].0,
                        "Value {value} is not greater than the previous upper limit {}.",
                        sut.buckets[index - 1].0
                    );
                }

                sut.record(value);
                model_count = model_count.wrapping_add(1);
                model_sum += value;

                assert_eq!(sut.count(), model_count);
                assert!(nearly_equal(sut.sum(), model_sum));
            }
            TestResult::passed()
        }

        QuickCheck::new()
            .tests(1_000)
            .max_tests(2_000)
            .quickcheck(inner as fn(Vec<f64>) -> TestResult);
    }
}
