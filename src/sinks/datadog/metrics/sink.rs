use std::{fmt, sync::Arc};

use async_trait::async_trait;
use chrono::Utc;
use futures_util::{
    StreamExt,
    future::ready,
    stream::{self, BoxStream},
};
use tower::Service;
use tracing::Instrument;
use vector_lib::{
    ByteSizeOf,
    event::{Event, Metric, MetricValue},
    internal_event::emit,
    partition::{PartitionDecision, Partitioner},
    sink::{PreparationError, StreamSink},
    stream::{
        BatcherSettings, DriverResponse,
        batcher::{config::BatchConfigParts, limiter::SizeLimit},
    },
};

use super::{
    config::{DatadogMetricsEndpoint, SeriesApiVersion},
    count_aggregation::{
        CountAggregationConfig, aggregate_counts, is_count, retained_finalizer_bytes,
    },
    encoder::encode_interval,
    normalizer::DatadogMetricsNormalizer,
    request_builder::DatadogMetricsRequestBuilder,
    service::DatadogMetricsRequest,
};
use crate::{
    internal_events::DatadogMetricsEncodingError,
    sinks::util::{
        SinkBuilderExt,
        buffer::metrics::{AggregatedSummarySplitter, MetricSplitter},
        request_builder::default_request_builder_concurrency_limit,
    },
};

/// Partitions metrics based on which Datadog API endpoint that they are sent to.
///
/// Generally speaking, all "basic" metrics -- counter, gauge, set, aggregated summary-- are sent to
/// the Series API, while distributions, aggregated histograms, and sketches (hehe) are sent to the
/// Sketches API.
struct DatadogMetricsTypePartitioner {
    series_api_version: SeriesApiVersion,
    aggregate_counts_enabled: bool,
}

impl Partitioner for DatadogMetricsTypePartitioner {
    type Item = Metric;
    type Key = (Option<Arc<str>>, DatadogMetricsEndpoint, bool);
    type Error = std::convert::Infallible;

    fn partition(
        &self,
        item: &Self::Item,
    ) -> Result<PartitionDecision<Self::Key>, PreparationError<Self::Error>> {
        let series = DatadogMetricsEndpoint::Series(self.series_api_version);
        let endpoint = match item.data().value() {
            MetricValue::Counter { .. }
            | MetricValue::Gauge { .. }
            | MetricValue::Set { .. }
            // AggregatedSummary will be split into counters and gauges during normalization.
            | MetricValue::AggregatedSummary { .. } => series,
            MetricValue::Distribution { .. }
            | MetricValue::AggregatedHistogram { .. }
            | MetricValue::Sketch { .. } => DatadogMetricsEndpoint::Sketches,
        };
        Ok(PartitionDecision::Route((
            item.metadata().datadog_api_key(),
            endpoint,
            // COUNT finalizer pressure must not split collapsible RATE batches.
            self.aggregate_counts_enabled && is_count(item),
        )))
    }
}

fn metric_batch_config(
    settings: BatcherSettings,
    aggregate_counts_enabled: bool,
) -> BatchConfigParts<SizeLimit<impl Fn(&Metric) -> usize>, Vec<Metric>> {
    settings.as_item_size_config(move |metric: &Metric| {
        let finalizer_bytes = if aggregate_counts_enabled && is_count(metric) {
            retained_finalizer_bytes(metric)
        } else {
            0
        };
        metric.size_of() + finalizer_bytes
    })
}

pub(crate) struct DatadogMetricsSink<S> {
    service: S,
    request_builder: DatadogMetricsRequestBuilder,
    series_batch_settings: BatcherSettings,
    sketches_batch_settings: BatcherSettings,
    protocol: String,
    series_api_version: SeriesApiVersion,
    count_aggregation: Option<CountAggregationConfig>,
}

impl<S> DatadogMetricsSink<S>
where
    S: Service<DatadogMetricsRequest> + Send,
    S::Error: fmt::Debug + Send + 'static,
    S::Future: Send + 'static,
    S::Response: DriverResponse,
{
    /// Creates a new `DatadogMetricsSink`.
    pub(super) const fn new(
        service: S,
        request_builder: DatadogMetricsRequestBuilder,
        series_batch_settings: BatcherSettings,
        sketches_batch_settings: BatcherSettings,
        protocol: String,
        series_api_version: SeriesApiVersion,
        count_aggregation: Option<CountAggregationConfig>,
    ) -> Self {
        DatadogMetricsSink {
            service,
            request_builder,
            series_batch_settings,
            sketches_batch_settings,
            protocol,
            series_api_version,
            count_aggregation,
        }
    }

    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(
        clippy::cast_possible_truncation,
        reason = "Preserve the existing numeric conversion until its bounds and overflow behavior are audited."
    )]
    async fn run_inner(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        let mut splitter: MetricSplitter<AggregatedSummarySplitter> = MetricSplitter::default();
        let series_batch_settings = self.series_batch_settings;
        let sketches_batch_settings = self.sketches_batch_settings;
        let aggregate_counts_enabled = self.count_aggregation.is_some();
        let partitioner = DatadogMetricsTypePartitioner {
            series_api_version: self.series_api_version,
            aggregate_counts_enabled,
        };

        let metrics = input
            // Convert `Event` to `Metric` so we don't have to deal with constant conversions.
            .filter_map(|event| ready(event.try_into_metric()))
            // Split aggregated summaries into individual metrics for count, sum, and the quantiles, which lets us
            // ensure that aggregated summaries effectively make it through normalization, as we can't actually
            // normalize them and so they would be dropped during normalization otherwise.
            .flat_map(|metric| stream::iter(splitter.split(metric)))
            // Converts "absolute" metrics to "incremental", and converts distributions and aggregated histograms into
            // sketches so that we can send them in a more DD-native format and thus avoid needing to directly specify
            // what quantiles to generate, etc.
            .normalized_with_default::<DatadogMetricsNormalizer>();
        let metrics = if let Some(config) = self.count_aggregation {
            aggregate_counts(metrics, series_batch_settings, config).boxed()
        } else {
            metrics.boxed()
        };

        metrics
            // We batch metrics by their endpoint: series endpoint for counters, gauge, and sets vs sketch endpoint for
            // distributions, aggregated histograms, and sketches. Each endpoint uses its own byte size
            // limit: 5 MiB for Series v2 and 60 MiB for Sketches.
            .batched_partitioned(
                partitioner,
                series_batch_settings.timeout,
                move |(_api_key, endpoint, _count)| {
                    let settings = match endpoint {
                        DatadogMetricsEndpoint::Series(_) => series_batch_settings,
                        DatadogMetricsEndpoint::Sketches => sketches_batch_settings,
                    };
                    metric_batch_config(settings, aggregate_counts_enabled)
                },
            )
            .unwrap_infallible()
            // Aggregate counters with identical timestamps, otherwise identical counters (same
            // series and same timestamp, when rounded to whole seconds) will be dropped in a
            // last-write-wins situation when they hit the DD metrics intake.
            //
            // This also sorts metrics by name, which significantly improves HTTP compression.
            .concurrent_map(
                default_request_builder_concurrency_limit(),
                move |((api_key, endpoint, _count), metrics)| {
                    // `concurrent_map` spawns this future on a detached task. The closure itself
                    // runs within `run_inner`'s span, so `in_current_span` captures the sink span
                    // here and re-enters it on the spawned task to preserve the sink's automatic
                    // component tags on any internal metrics/logs emitted during aggregation.
                    Box::pin(
                        async move {
                            let collapsed_metrics =
                                sort_and_collapse_counters_by_series_and_timestamp(
                                    metrics,
                                    aggregate_counts_enabled,
                                );
                            ((api_key, endpoint), collapsed_metrics)
                        }
                        .in_current_span(),
                    )
                },
            )
            // We build our requests "incrementally", which means that for a single batch of metrics, we might generate
            // N requests to send them all, as Datadog has API-level limits on payload size, so we keep adding metrics
            // to a request until we reach the limit, and then create a new request, and so on and so forth, until all
            // metrics have been turned into a request.
            .incremental_request_builder(self.request_builder)
            // This unrolls the vector of request results that our request builder generates.
            .flat_map(stream::iter)
            // Generating requests _can_ fail, so we log and filter out errors here.
            .filter_map(|request| async move {
                match request {
                    Err(e) => {
                        let (reason, error_code, dropped_events) = e.into_parts();
                        emit(DatadogMetricsEncodingError {
                            reason: reason.as_str(),
                            error_code,
                            dropped_events: dropped_events as usize,
                        });
                        None
                    }
                    Ok(req) => Some(req),
                }
            })
            // Finally, we generate the driver which will take our requests, send them off, and appropriately handle
            // finalization of the events, and logging/metrics, as the requests are responded to.
            .into_driver(self.service)
            .protocol(self.protocol)
            .run()
            .await
    }
}

#[async_trait]
impl<S> StreamSink<Event> for DatadogMetricsSink<S>
where
    S: Service<DatadogMetricsRequest> + Send,
    S::Error: fmt::Debug + Send + 'static,
    S::Future: Send + 'static,
    S::Response: DriverResponse,
{
    async fn run(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        // Rust has issues with lifetimes and generics, which `async_trait` exacerbates, so we write
        // a normal async fn in `DatadogMetricsSink` itself, and then call out to it from this trait
        // implementation, which makes the compiler happy.
        self.run_inner(input).await
    }
}

/// Collapses counters by series and timestamp, leaving all other metrics unmodified.
/// The return value is sorted by metric series, which is desirable for compression. A sorted vector
/// tends to compress better than a random ordering by 2-3x (JSON encoded, deflate algorithm).
///
/// Note that the time complexity of this function is O(n log n) and the space complexity is O(1).
/// If needed, we can trade space for time by using a `HashMap`, which would be O(n) time and O(n) space.
fn sort_and_collapse_counters_by_series_and_timestamp(
    mut metrics: Vec<Metric>,
    aggregate_counts_enabled: bool,
) -> Vec<Metric> {
    let now_ts = Utc::now().timestamp();

    // Sort by series and timestamp which is required for the below dedupe to behave as desired.
    // This also tends to compress better than a random ordering by 2-3x (JSON encoded, deflate algorithm).
    // Note that `sort_unstable_by_key` would be simpler but results in lifetime errors without cloning.
    metrics.sort_unstable_by(|a, b| {
        (
            a.value().as_name(),
            a.series(),
            encode_interval(a),
            a.timestamp().map_or(now_ts, |dt| dt.timestamp()),
        )
            .cmp(&(
                b.value().as_name(),
                b.series(),
                encode_interval(b),
                b.timestamp().map_or(now_ts, |dt| dt.timestamp()),
            ))
    });

    // Aggregate counters that share the same series and timestamp.
    // While `coalesce` is semantically more fitting here than `dedupe_by`, we opt for the latter because
    // they share the same functionality and `dedupe_by`'s implementation is more optimized, doing the
    // operation in place.
    metrics.dedup_by(|left, right| {
        // COUNTs have already been grouped by their encoded identity before batching. Raw
        // MetricSeries equality can equate different encoded hosts from multivalued tags.
        if aggregate_counts_enabled && left.interval_ms().is_none() {
            return false;
        }
        if left.series() != right.series() || encode_interval(left) != encode_interval(right) {
            return false;
        }

        let left_ts = left.timestamp().map_or(now_ts, |dt| dt.timestamp());
        let right_ts = right.timestamp().map_or(now_ts, |dt| dt.timestamp());
        if left_ts != right_ts {
            return false;
        }

        // Only aggregate counters. All other types can be skipped.
        if let (
            MetricValue::Counter { value: left_value },
            MetricValue::Counter { value: right_value },
        ) = (left.value(), right.value_mut())
        {
            // NOTE: The docs for `dedup_by` specify that if `left`/`right` are equal, then
            // `left` is the element that gets removed.
            *right_value += left_value;
            right
                .metadata_mut()
                .merge_finalizers(left.metadata_mut().take_finalizers());

            true
        } else {
            false
        }
    });

    metrics
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, num::NonZeroU32, time::Duration};

    use chrono::{DateTime, Utc};
    use futures_util::{FutureExt as _, StreamExt as _, stream};
    use proptest::prelude::*;
    use vector_lib::metric_tags;
    use vector_lib::{
        ByteSizeOf,
        event::{
            BatchNotifier, BatchStatus, EventStatus, Metric, MetricKind, MetricValue,
            metric::MetricSketch,
        },
        metrics::AgentDDSketch,
        stream::BatcherSettings,
    };

    use super::{
        DatadogMetricsTypePartitioner, metric_batch_config,
        sort_and_collapse_counters_by_series_and_timestamp,
    };
    use crate::sinks::datadog::metrics::count_aggregation::{
        CountAggregationConfig, aggregate_counts,
    };
    use crate::sinks::{datadog::metrics::config::SeriesApiVersion, util::SinkBuilderExt};

    #[tokio::test(start_paused = true)]
    async fn request_batching_accounts_for_aggregated_count_finalizers() {
        for aggregate_counts_enabled in [true, false] {
            let settings = BatcherSettings {
                timeout: Duration::from_secs(60),
                size_limit: 5_242_880,
                item_limit: 100_000,
            };
            let (notifier, mut receiver) = BatchNotifier::new_with_receiver();
            let input = stream::iter(
                (0..64).map(|_| create_counter("requests", 1.0).with_batch_notifier(&notifier)),
            );
            let mut metrics = aggregate_counts(input, settings, CountAggregationConfig::default())
                .collect::<Vec<_>>()
                .await;
            drop(notifier);
            assert_eq!(metrics.len(), 1);
            let metric = metrics.pop().unwrap();
            assert_eq!(metric.metadata().finalizers().len(), 64);
            let settings = BatcherSettings {
                size_limit: metric.size_of() + 1,
                ..settings
            };
            let input = stream::iter([metric]).chain(stream::pending());
            let mut batches = input
                .batched_partitioned(
                    DatadogMetricsTypePartitioner {
                        series_api_version: SeriesApiVersion::V2,
                        aggregate_counts_enabled,
                    },
                    settings.timeout,
                    move |_| metric_batch_config(settings, aggregate_counts_enabled),
                )
                .unwrap_infallible();
            let before = tokio::time::Instant::now();
            let immediate = batches.next().now_or_never();
            let (_, batch) = if aggregate_counts_enabled {
                immediate
                    .expect("retained finalizers must flush before the long timeout")
                    .unwrap()
            } else {
                assert!(immediate.is_none());
                tokio::time::advance(settings.timeout).await;
                batches.next().await.unwrap()
            };
            assert_eq!(
                tokio::time::Instant::now() - before,
                if aggregate_counts_enabled {
                    Duration::ZERO
                } else {
                    settings.timeout
                }
            );
            assert_eq!(batch.len(), 1);
            assert_eq!(batch[0].value(), &MetricValue::Counter { value: 64.0 });
            assert_eq!(batch[0].metadata().finalizers().len(), 64);
            assert!((&mut receiver).now_or_never().is_none());
            batch[0].metadata().update_status(EventStatus::Delivered);
            drop(batch);
            assert_eq!(receiver.await, BatchStatus::Delivered);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn request_batching_keeps_other_metrics_legacy_sizing() {
        let metrics = [
            create_gauge("gauge", 1.0),
            create_counter("rate", 1.0).with_interval_ms(NonZeroU32::new(1_000)),
            Metric::new(
                "sketch",
                MetricKind::Incremental,
                MetricValue::Sketch {
                    sketch: MetricSketch::AgentDDSketch(AgentDDSketch::with_agent_defaults()),
                },
            ),
        ];
        for metric in metrics {
            let (notifier, mut receiver) = BatchNotifier::new_with_receiver();
            let metric = metric.with_batch_notifier(&notifier);
            drop(notifier);
            assert_eq!(metric.metadata().finalizers().len(), 1);
            let settings = BatcherSettings {
                timeout: Duration::from_secs(60),
                size_limit: metric.size_of() + 1,
                item_limit: 100_000,
            };
            let mut batches = stream::iter([metric])
                .chain(stream::pending())
                .batched_partitioned(
                    DatadogMetricsTypePartitioner {
                        series_api_version: SeriesApiVersion::V2,
                        aggregate_counts_enabled: true,
                    },
                    settings.timeout,
                    move |_| metric_batch_config(settings, true),
                )
                .unwrap_infallible();
            assert!(batches.next().now_or_never().is_none());
            tokio::time::advance(settings.timeout).await;
            let (_, batch) = batches.next().await.unwrap();
            assert_eq!(batch.len(), 1);
            assert!((&mut receiver).now_or_never().is_none());
            batch[0].metadata().update_status(EventStatus::Delivered);
            drop(batch);
            assert_eq!(receiver.await, BatchStatus::Delivered);
        }
    }

    #[tokio::test]
    async fn count_finalizer_pressure_keeps_matching_rates_in_one_batch() {
        for aggregate_counts_enabled in [true, false] {
            let settings = BatcherSettings {
                timeout: Duration::from_secs(60),
                size_limit: 5_242_880,
                item_limit: 100_000,
            };
            let (notifier, receiver) = BatchNotifier::new_with_receiver();
            let mut counts = aggregate_counts(
                stream::iter(
                    (0..64).map(|_| create_counter("count", 1.0).with_batch_notifier(&notifier)),
                ),
                settings,
                CountAggregationConfig::default(),
            )
            .collect::<Vec<_>>()
            .await;
            drop(notifier);
            let count = counts.pop().unwrap();
            let timestamp = Utc::now();
            let rate = create_counter("rate", 3.0)
                .with_interval_ms(NonZeroU32::new(1_000))
                .with_timestamp(Some(timestamp));
            let settings = BatcherSettings {
                size_limit: count.size_of() + 2 * rate.size_of() + 1,
                ..settings
            };
            let batches = stream::iter([rate.clone(), count, rate])
                .batched_partitioned(
                    DatadogMetricsTypePartitioner {
                        series_api_version: SeriesApiVersion::V2,
                        aggregate_counts_enabled,
                    },
                    settings.timeout,
                    move |_| metric_batch_config(settings, aggregate_counts_enabled),
                )
                .unwrap_infallible()
                .collect::<Vec<_>>()
                .await;
            assert_eq!(batches.len(), if aggregate_counts_enabled { 2 } else { 1 });
            let metrics = batches
                .into_iter()
                .flat_map(|(_, batch)| {
                    sort_and_collapse_counters_by_series_and_timestamp(
                        batch,
                        aggregate_counts_enabled,
                    )
                })
                .collect::<Vec<_>>();
            let rates = metrics
                .iter()
                .filter(|metric| metric.interval_ms().is_some())
                .collect::<Vec<_>>();
            assert_eq!(
                rates.len(),
                1,
                "COUNT pressure must not split matching RATEs"
            );
            assert_eq!(rates[0].value(), &MetricValue::Counter { value: 6.0 });
            assert_eq!(metrics.len(), 2);
            for metric in &metrics {
                metric.metadata().update_status(EventStatus::Delivered);
            }
            drop(metrics);
            assert_eq!(receiver.await, BatchStatus::Delivered);
        }
    }

    fn arb_collapsible_metrics() -> impl Strategy<Value = Vec<Metric>> {
        let ts = Utc::now();

        any::<Vec<(u16, MetricValue)>>().prop_map(move |values| {
            let mut unique_metrics = HashSet::new();
            values
                .into_iter()
                .map(|(id, value)| {
                    let name = format!("{}-{id}", value.as_name());
                    Metric::new(name, MetricKind::Incremental, value).with_timestamp(Some(ts))
                })
                // Filter out duplicates other than counters. We do this to prevent false positives. False positives would occur
                // because we don't collapse other metric types and we can't sort metrics by their values.
                .filter(|metric| {
                    matches!(metric.value(), MetricValue::Counter { .. })
                        || unique_metrics.insert(metric.series().clone())
                })
                .collect()
        })
    }

    fn create_counter(name: &str, value: f64) -> Metric {
        Metric::new(
            name,
            MetricKind::Incremental,
            MetricValue::Counter { value },
        )
    }

    fn create_gauge(name: &str, value: f64) -> Metric {
        Metric::new(name, MetricKind::Incremental, MetricValue::Gauge { value })
    }

    #[test]
    fn collapse_keeps_count_and_rate_intervals_separate() {
        let timestamp = Utc::now();
        let input = vec![
            create_counter("requests", 3.0).with_timestamp(Some(timestamp)),
            create_counter("requests", 10.0)
                .with_timestamp(Some(timestamp))
                .with_interval_ms(NonZeroU32::new(1_000)),
            create_counter("requests", 20.0)
                .with_timestamp(Some(timestamp))
                .with_interval_ms(NonZeroU32::new(2_000)),
            create_counter("requests", 4.0).with_timestamp(Some(timestamp)),
        ];
        let output = sort_and_collapse_counters_by_series_and_timestamp(input, false);
        assert_eq!(output.len(), 3);
        for (metric, (interval, value)) in output.iter().zip([
            (None, 7.0),
            (NonZeroU32::new(1_000), 10.0),
            (NonZeroU32::new(2_000), 20.0),
        ]) {
            assert_eq!(metric.interval_ms(), interval);
            assert_eq!(metric.value(), &MetricValue::Counter { value });
        }
    }

    #[test]
    fn collapse_rates_with_equivalent_encoded_intervals() {
        let timestamp = Utc::now();
        let mut input = vec![create_counter("requests", 3.0).with_timestamp(Some(timestamp))];
        for (interval, value) in [
            (1_000, 10.0),
            (1_100, 20.0),
            (1_500, 30.0),
            (1_900, 40.0),
            (2_000, 50.0),
        ] {
            input.push(
                create_counter("requests", value)
                    .with_timestamp(Some(timestamp))
                    .with_interval_ms(NonZeroU32::new(interval)),
            );
        }
        for aggregate_counts_enabled in [false, true] {
            let output = sort_and_collapse_counters_by_series_and_timestamp(
                input.clone(),
                aggregate_counts_enabled,
            );
            assert_eq!(output.len(), 3);
            for (metric, (interval, value)) in
                output
                    .iter()
                    .zip([(None, 3.0), (Some(1), 100.0), (Some(2), 50.0)])
            {
                assert_eq!(
                    metric.interval_ms().map(|interval| interval.get() / 1_000),
                    interval
                );
                assert_eq!(metric.value(), &MetricValue::Counter { value });
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn collapse_does_not_remerge_preaggregated_count_hosts() {
        let input =
            [("first", "second", 3.0), ("second", "first", 5.0)].map(|(first, second, value)| {
                let mut tags = metric_tags!();
                tags.insert("host".into(), first);
                tags.insert("host".into(), second);
                create_counter("requests", value).with_tags(Some(tags))
            });
        assert_eq!(input[0].series(), input[1].series());
        let metrics = aggregate_counts(
            stream::iter(input),
            BatcherSettings {
                timeout: Duration::from_secs(1),
                size_limit: 5_242_880,
                item_limit: 100_000,
            },
            CountAggregationConfig::default(),
        )
        .collect()
        .await;
        let output = sort_and_collapse_counters_by_series_and_timestamp(metrics, true);
        assert_eq!(output.len(), 2);
        let mut actual: Vec<_> = output
            .iter()
            .map(|metric| {
                let MetricValue::Counter { value } = metric.value() else {
                    unreachable!()
                };
                (metric.tags().unwrap().get("host").unwrap(), *value)
            })
            .collect();
        actual.sort_by_key(|(host, _)| *host);
        assert_eq!(actual, [("first", 5.0), ("second", 3.0)]);
    }

    #[test]
    fn collapse_no_metrics() {
        let input = Vec::new();
        let expected = input.clone();
        let actual = sort_and_collapse_counters_by_series_and_timestamp(input, false);

        assert_eq!(expected, actual);
    }

    #[test]
    fn collapse_single_metric() {
        let input = vec![create_counter("basic", 42.0)];
        let expected = input.clone();
        let actual = sort_and_collapse_counters_by_series_and_timestamp(input, false);

        assert_eq!(expected, actual);
    }

    #[test]
    fn collapse_identical_metrics_gauge() {
        let input = vec![create_gauge("basic", 42.0), create_gauge("basic", 42.0)];
        let expected = input.clone();
        let actual = sort_and_collapse_counters_by_series_and_timestamp(input, false);

        assert_eq!(expected, actual);

        let gauge_value = 41.0;
        let input = vec![
            create_gauge("basic", gauge_value),
            create_gauge("basic", gauge_value),
            create_gauge("basic", gauge_value),
            create_gauge("basic", gauge_value),
            create_gauge("basic", gauge_value),
            create_gauge("basic", gauge_value),
            create_gauge("basic", gauge_value),
        ];
        let expected = input.clone();
        let actual = sort_and_collapse_counters_by_series_and_timestamp(input, false);

        assert_eq!(expected, actual);
    }

    #[test]
    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(
        clippy::cast_precision_loss,
        reason = "Preserve the existing numeric conversion and precision until its bounds are audited."
    )]
    fn collapse_identical_metrics_counter() {
        let counter_value = 42.0;
        let input = vec![
            create_counter("basic", counter_value),
            create_counter("basic", counter_value),
            create_counter("basic", counter_value),
            create_counter("basic", counter_value),
            create_counter("basic", counter_value),
            create_counter("basic", counter_value),
            create_counter("basic", counter_value),
        ];

        let expected_counter_value = input.len() as f64 * counter_value;
        let expected = vec![create_counter("basic", expected_counter_value)];
        let actual = sort_and_collapse_counters_by_series_and_timestamp(input, false);

        assert_eq!(expected, actual);
    }

    #[test]
    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(
        clippy::cast_precision_loss,
        reason = "Preserve the existing numeric conversion and precision until its bounds are audited."
    )]
    fn collapse_identical_metrics_counter_unsorted() {
        let gauge_value = 1.0;
        let counter_value = 42.0;
        let input = vec![
            create_gauge("gauge", gauge_value),
            create_counter("basic", counter_value),
            create_counter("basic", counter_value),
            create_counter("basic", counter_value),
            create_gauge("gauge", gauge_value),
            create_counter("basic", counter_value),
            create_counter("basic", counter_value),
            create_counter("basic", counter_value),
            create_counter("basic", counter_value),
        ];

        let expected_counter_value = (input.len() - 2) as f64 * counter_value;
        let expected = vec![
            create_counter("basic", expected_counter_value),
            create_gauge("gauge", gauge_value),
            create_gauge("gauge", gauge_value),
        ];
        let actual = sort_and_collapse_counters_by_series_and_timestamp(input, false);

        assert_eq!(expected, actual);
    }

    #[test]
    fn sort_metric_type_is_primary_sort_key() {
        // The sort key is (type_name, series, timestamp). "counter" < "gauge" alphabetically,
        // so a counter must always precede a gauge regardless of series name.
        let input = vec![
            create_gauge("aaa", 1.0),
            create_counter("zzz", 1.0),
            create_counter("aaa", 1.0),
        ];
        let expected = vec![
            create_counter("aaa", 1.0),
            create_counter("zzz", 1.0),
            create_gauge("aaa", 1.0),
        ];
        let actual = sort_and_collapse_counters_by_series_and_timestamp(input, false);
        assert_eq!(expected, actual);
    }

    #[test]
    fn collapse_identical_metrics_multiple_timestamps() {
        let ts_1 = Utc::now() - Duration::from_secs(5);
        let ts_2 = ts_1 - Duration::from_secs(5);
        let counter_value = 42.0;
        let input = vec![
            create_counter("basic", counter_value),
            create_counter("basic", counter_value).with_timestamp(Some(ts_1)),
            create_counter("basic", counter_value).with_timestamp(Some(ts_2)),
            create_counter("basic", counter_value),
            create_counter("basic", counter_value).with_timestamp(Some(ts_2)),
            create_counter("basic", counter_value).with_timestamp(Some(ts_1)),
            create_counter("basic", counter_value),
        ];

        let expected = vec![
            create_counter("basic", counter_value * 2.).with_timestamp(Some(ts_2)),
            create_counter("basic", counter_value * 2.).with_timestamp(Some(ts_1)),
            create_counter("basic", counter_value * 3.),
        ];
        let actual = sort_and_collapse_counters_by_series_and_timestamp(input, false);

        assert_eq!(expected, actual);
    }

    #[test]
    fn collapse_identical_metrics_with_tags() {
        let counter_value = 42.0;
        let input = vec![
            create_counter("basic", counter_value).with_tags(Some(metric_tags!("a" => "a"))),
            create_counter("basic", counter_value).with_tags(Some(metric_tags!(
                "a" => "a",
                "b" => "b",
            ))),
            create_counter("basic", counter_value),
            create_counter("basic", counter_value).with_tags(Some(metric_tags!(
                "b" => "b",
                "a" => "a",
            ))),
            create_counter("basic", counter_value),
            create_counter("basic", counter_value),
            create_counter("basic", counter_value).with_tags(Some(metric_tags!("a" => "a"))),
        ];

        let expected = vec![
            create_counter("basic", counter_value * 3.),
            create_counter("basic", counter_value * 2.).with_tags(Some(metric_tags!("a" => "a"))),
            create_counter("basic", counter_value * 2.).with_tags(Some(metric_tags!(
                "a" => "a",
                "b" => "b",
            ))),
        ];
        let actual = sort_and_collapse_counters_by_series_and_timestamp(input, false);

        assert_eq!(expected, actual);
    }

    #[derive(Eq, Ord, PartialEq, PartialOrd)]
    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(
        clippy::struct_field_names,
        reason = "Preserve existing field names and their configuration or API contracts."
    )]
    struct MetricCollapseSort {
        metric_type: &'static str,
        metric_name: String,
        metric_ts: Option<DateTime<Utc>>,
    }

    impl MetricCollapseSort {
        fn from_metric(metric: &Metric) -> Self {
            Self {
                metric_type: metric.value().as_name(),
                metric_name: metric.name().to_string(),
                metric_ts: metric.timestamp(),
            }
        }
    }

    fn collapse_dedup_fn(left: &mut Metric, right: &mut Metric) -> bool {
        let series_eq = left.series() == right.series();
        let timestamp_eq = left.timestamp() == right.timestamp();
        if !series_eq || !timestamp_eq {
            return false;
        }

        match (left.value_mut(), right.value_mut()) {
            (
                MetricValue::Counter { value: left_value },
                MetricValue::Counter { value: right_value },
            ) => {
                // NOTE: The docs for `dedup_by` specify that if `left`/`right` are equal, then
                // `left` is the element that gets removed.
                *right_value += *left_value;
                true
            }
            // Only counters can be equivalent for the purpose of this test.
            _ => false,
        }
    }

    proptest! {
        #[test]
        fn test_counter_collapse(input in arb_collapsible_metrics()) {
            let mut expected_output = input.clone();
            expected_output.sort_by_cached_key(MetricCollapseSort::from_metric);
            expected_output.dedup_by(collapse_dedup_fn);

            let actual_output = sort_and_collapse_counters_by_series_and_timestamp(input, false);

            prop_assert_eq!(expected_output, actual_output);
        }
    }
}
