use snafu::Snafu;

use crate::event::metric::Sample;

#[derive(Debug, Snafu)]
pub enum ValidationError {
    #[snafu(display("Quantiles must be in range [0.0,1.0]"))]
    QuantileOutOfRange,
}

#[derive(Debug)]
pub struct DistributionStatistic {
    pub min: f64,
    pub max: f64,
    pub median: f64,
    pub avg: f64,
    pub sum: f64,
    pub count: u64,
    /// (quantile, value)
    pub quantiles: Vec<(f64, f64)>,
}

impl DistributionStatistic {
    /// Computes distribution statistics from weighted samples.
    ///
    /// # Panics
    ///
    /// Panics if a quantile selects beyond the histogram.
    #[must_use]
    pub fn from_samples(source: &[Sample], quantiles: &[f64]) -> Option<Self> {
        let mut bins = source
            .iter()
            .filter(|sample| sample.rate > 0)
            .copied()
            .collect::<Vec<_>>();

        match bins.len() {
            0 => None,
            1 => Some({
                let val = bins[0].value;
                let count = bins[0].rate;
                Self {
                    min: val,
                    max: val,
                    median: val,
                    avg: val,
                    sum: val * f64::from(count),
                    count: u64::from(count),
                    quantiles: quantiles.iter().map(|&p| (p, val)).collect(),
                }
            }),
            _ => Some({
                bins.sort_unstable_by(|a, b| a.value.total_cmp(&b.value));

                let min = bins.first().unwrap().value;
                let max = bins.last().unwrap().value;
                let sum = bins
                    .iter()
                    .map(|sample| sample.value * f64::from(sample.rate))
                    .sum::<f64>();

                // The rates can add up past `u32::MAX`, so count them as a `u64`.
                let counts = bins
                    .iter()
                    .scan(0, |count, sample| {
                        *count += u64::from(sample.rate);
                        Some(*count)
                    })
                    .collect::<Vec<_>>();
                let count = *counts.last().unwrap();

                #[expect(
                    clippy::cast_precision_loss,
                    reason = "Rounding the count costs no more than the average's own float precision."
                )]
                let avg = sum / count as f64;

                let median = find_quantile(&bins, &counts, 0.5);
                let quantiles = quantiles
                    .iter()
                    .map(|&p| (p, find_quantile(&bins, &counts, p)))
                    .collect();

                Self {
                    min,
                    max,
                    median,
                    avg,
                    sum,
                    count,
                    quantiles,
                }
            }),
        }
    }
}

/// `counts` is the cumulative histogram of `bins`.
/// We are using R-3 (without choosing the even integer in the case of a tie),
/// it might be preferable to use a more common function, such as R-7.
///
/// List of quantile functions:
/// <https://en.wikipedia.org/wiki/Quantile#Estimating_quantiles_from_a_sample>
fn find_quantile(bins: &[Sample], counts: &[u64], p: f64) -> f64 {
    let count = *counts.last().expect("bins is empty");
    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "Preserve rounded index conversion."
    )]
    // A count above 2^53 isn't exact as a float, so the top quantile takes the last rank directly.
    let index = if p >= 1.0 {
        count
    } else {
        (p * count as f64).round() as u64
    };
    find_sample(bins, counts, index)
}

/// `counts` is the cumulative histogram of `bins`.
/// Return the i-th smallest value,
/// i starts from 1 (i == 1 mean the smallest value).
/// i == 0 is equivalent to i == 1.
fn find_sample(bins: &[Sample], counts: &[u64], i: u64) -> f64 {
    let index = match counts.binary_search(&i) {
        Ok(index) | Err(index) => index,
    };
    bins[index].value
}

/// Validates that quantiles lie within the unit interval.
///
/// # Errors
///
/// Returns an error for quantiles outside `[0, 1]`, including NaN.
pub fn validate_quantiles(quantiles: &[f64]) -> Result<(), ValidationError> {
    if quantiles
        .iter()
        .all(|&quantile| (0.0..=1.0).contains(&quantile))
    {
        Ok(())
    } else {
        Err(ValidationError::QuantileOutOfRange)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    impl PartialEq<Self> for DistributionStatistic {
        fn eq(&self, other: &Self) -> bool {
            self.min == other.min
                && self.max == other.max
                && self.median == other.median
                && self.avg == other.avg
                && self.sum == other.sum
                && self.count == other.count
                && self
                    .quantiles
                    .iter()
                    .zip(other.quantiles.iter())
                    .all(|(this, other)| this.0 == other.0 && this.1 == other.1)
        }
    }

    impl Eq for DistributionStatistic {}

    fn samples(v: &[(f64, u32)]) -> Vec<Sample> {
        v.iter()
            .map(|&(value, rate)| Sample { value, rate })
            .collect()
    }

    #[test]
    fn test_distribution() {
        // should return None on empty input
        assert_eq!(DistributionStatistic::from_samples(&[], &[0.5]), None);
        assert_eq!(
            DistributionStatistic::from_samples(&samples(&[(0.0, 0)]), &[0.5]),
            None
        );

        // test len == 1 case
        assert_eq!(
            DistributionStatistic::from_samples(&samples(&[(0.9, 100)]), &[0.5],).unwrap(),
            DistributionStatistic {
                min: 0.9,
                max: 0.9,
                median: 0.9,
                avg: 0.9,
                sum: 90.0,
                count: 100,
                quantiles: vec![(0.5, 0.9)],
            }
        );

        assert_eq!(
            DistributionStatistic::from_samples(
                &samples(&[(1.0, 1), (2.0, 1), (3.0, 1), (4.0, 1), (5.0, 1)]),
                &[]
            )
            .unwrap(),
            DistributionStatistic {
                min: 1.0,
                max: 5.0,
                median: 3.0,
                avg: 3.0,
                sum: 15.0,
                count: 5,
                quantiles: Vec::new(),
            }
        );

        assert_eq!(
            DistributionStatistic::from_samples(
                &samples(&[(1.0, 1), (2.0, 1), (4.0, 1), (3.0, 1)]),
                &[0.0, 1.0, 0.9]
            )
            .unwrap(),
            DistributionStatistic {
                min: 1.0,
                max: 4.0,
                median: 2.0,
                avg: 2.5,
                sum: 10.0,
                count: 4,
                quantiles: vec![(0.0, 1.0), (1.0, 4.0), (0.9, 4.0)],
            }
        );

        assert_eq!(
            DistributionStatistic::from_samples(
                &samples(&[(1.0, 2), (2.0, 1), (3.0, 4), (4.0, 3)]),
                &[0.75, 0.3, 0.31, 0.29, 0.24],
            )
            .unwrap(),
            DistributionStatistic {
                min: 1.0,
                max: 4.0,
                median: 3.0,
                avg: 2.8,
                sum: 28.0,
                count: 10,
                quantiles: vec![
                    (0.75, 4.0),
                    (0.3, 2.0),
                    (0.31, 2.0),
                    (0.29, 2.0),
                    (0.24, 1.0)
                ],
            }
        );

        // the rates add up past u32::MAX
        assert_eq!(
            DistributionStatistic::from_samples(
                &samples(&[(1.0, u32::MAX), (2.0, u32::MAX)]),
                &[0.25, 0.75],
            )
            .unwrap(),
            DistributionStatistic {
                min: 1.0,
                max: 2.0,
                median: 1.0,
                avg: 1.5,
                sum: 3.0 * f64::from(u32::MAX),
                count: 2 * u64::from(u32::MAX),
                quantiles: vec![(0.25, 1.0), (0.75, 2.0)],
            }
        );
    }

    #[test]
    fn last_quantile_of_a_large_count() {
        let bins = samples(&[(1.0, 1), (2.0, 1)]);
        // the count rounds up as a float
        assert_eq!(find_quantile(&bins, &[1, (1 << 53) + 3], 1.0), 2.0);
        // the count rounds down as a float
        assert_eq!(find_quantile(&bins, &[1 << 53, (1 << 53) + 1], 1.0), 2.0);
    }

    #[test]
    fn sort_unstable_doesnt_panic() {
        let to_float = f64::from;

        let v: Vec<f64> = (0..=15)
            .map(to_float)
            .chain(std::iter::once(f64::NAN))
            .chain((16..=20).map(to_float))
            .rev()
            .collect();

        // For <20 items the internal sort implementation is different and doesn't panic
        assert!(v.len() > 20);

        let rates: Vec<u32> = std::iter::repeat([1]).flatten().take(v.len()).collect();
        let s: Vec<(f64, u32)> = v.into_iter().zip(rates).collect();
        drop(DistributionStatistic::from_samples(
            &samples(&s),
            &[0.0, 1.0],
        ));
    }
}
