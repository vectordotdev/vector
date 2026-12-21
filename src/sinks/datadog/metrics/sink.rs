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
}

impl Partitioner for DatadogMetricsTypePartitioner {
    type Item = Metric;
    type Key = (Option<Arc<str>>, DatadogMetricsEndpoint);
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

fn prepare_metrics(
    input: BoxStream<'_, Event>,
    settings: BatcherSettings,
    count_aggregation: Option<CountAggregationConfig>,
) -> BoxStream<'_, Metric> {
    let metrics = input.filter_map(|event| ready(event.try_into_metric()));
    if let Some(config) = count_aggregation {
        // Validate before normalization can turn absolute counters or summaries into COUNTs.
        aggregate_counts(metrics, settings, config).boxed()
    } else {
        let mut splitter: MetricSplitter<AggregatedSummarySplitter> = MetricSplitter::default();
        metrics
            .flat_map(move |metric| stream::iter(splitter.split(metric)))
            .normalized_with_default::<DatadogMetricsNormalizer>()
            .boxed()
    }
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
        let series_batch_settings = self.series_batch_settings;
        let sketches_batch_settings = self.sketches_batch_settings;
        let aggregate_counts_enabled = self.count_aggregation.is_some();
        let partitioner = DatadogMetricsTypePartitioner {
            series_api_version: self.series_api_version,
        };

        let metrics = prepare_metrics(input, series_batch_settings, self.count_aggregation);

        metrics
            // We batch metrics by their endpoint: series endpoint for counters, gauge, and sets vs sketch endpoint for
            // distributions, aggregated histograms, and sketches. Each endpoint uses its own byte size
            // limit: 5 MiB for Series v2 and 60 MiB for Sketches.
            .batched_partitioned(
                partitioner,
                series_batch_settings.timeout,
                move |(_api_key, endpoint)| {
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
                move |((api_key, endpoint), metrics)| {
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
    let counter_interval = |metric: &Metric| match metric.value() {
        MetricValue::Counter { .. } => encode_interval(metric),
        _ => None,
    };

    // Sort by series and timestamp which is required for the below dedupe to behave as desired.
    // This also tends to compress better than a random ordering by 2-3x (JSON encoded, deflate algorithm).
    // Note that `sort_unstable_by_key` would be simpler but results in lifetime errors without cloning.
    metrics.sort_unstable_by(|a, b| {
        (
            a.value().as_name(),
            a.series(),
            counter_interval(a),
            a.timestamp().map_or(now_ts, |dt| dt.timestamp()),
        )
            .cmp(&(
                b.value().as_name(),
                b.series(),
                counter_interval(b),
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
        if left.series() != right.series() || counter_interval(left) != counter_interval(right) {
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
    use futures_util::{FutureExt as _, Stream, StreamExt as _, stream};
    use proptest::prelude::*;
    use vector_lib::metric_tags;
    use vector_lib::{
        ByteSizeOf,
        event::{
            BatchNotifier, BatchStatus, Event, EventStatus, Metric, MetricKind, MetricValue,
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

    fn batch_metrics(
        input: impl Stream<Item = Metric> + Unpin,
        settings: BatcherSettings,
        aggregate_counts_enabled: bool,
    ) -> impl Stream<Item = Vec<Metric>> + Unpin {
        input
            .batched_partitioned(
                DatadogMetricsTypePartitioner {
                    series_api_version: SeriesApiVersion::V2,
                },
                settings.timeout,
                move |_| metric_batch_config(settings, aggregate_counts_enabled),
            )
            .unwrap_infallible()
            .map(|(_, batch)| batch)
    }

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
            let mut batches = batch_metrics(input, settings, aggregate_counts_enabled);
            let before = tokio::time::Instant::now();
            let immediate = batches.next().now_or_never();
            let batch = if aggregate_counts_enabled {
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
            let mut batches = batch_metrics(
                stream::iter([metric]).chain(stream::pending()),
                settings,
                true,
            );
            assert!(batches.next().now_or_never().is_none());
            tokio::time::advance(settings.timeout).await;
            let batch = batches.next().await.unwrap();
            assert_eq!(batch.len(), 1);
            assert!((&mut receiver).now_or_never().is_none());
            batch[0].metadata().update_status(EventStatus::Delivered);
            drop(batch);
            assert_eq!(receiver.await, BatchStatus::Delivered);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn dedicated_count_mode_rejects_before_normalization() {
        let timestamp = Utc::now();
        let unsupported = [
            Metric::new(
                "absolute",
                MetricKind::Absolute,
                MetricValue::Counter { value: 3.0 },
            ),
            create_counter("timestamped", 3.0).with_timestamp(Some(timestamp)),
            create_counter("rate", 3.0).with_interval_ms(NonZeroU32::new(1_000)),
            create_gauge("gauge", 3.0),
        ];
        for metric in unsupported {
            let (notifier, receiver) = BatchNotifier::new_with_receiver();
            let input =
                stream::iter([Event::Metric(metric.with_batch_notifier(&notifier))]).boxed();
            drop(notifier);
            let output: Vec<_> = super::prepare_metrics(
                input,
                BatcherSettings {
                    timeout: Duration::from_secs(60),
                    size_limit: 5_242_880,
                    item_limit: 100_000,
                },
                Some(CountAggregationConfig::default()),
            )
            .collect()
            .await;
            assert_eq!(output, [] as [Metric; 0]);
            assert_eq!(receiver.await, BatchStatus::Rejected);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn legacy_path_preserves_timestamped_count_replay() {
        let timestamp = Utc::now();
        let metric = create_counter("replay", 3.0).with_timestamp(Some(timestamp));
        let replay = metric.clone();
        let input = stream::iter([Event::Metric(metric)])
            .chain(stream::once(async move {
                tokio::time::sleep(Duration::from_secs(2)).await;
                Event::Metric(replay)
            }))
            .boxed();
        let output: Vec<_> = super::prepare_metrics(
            input,
            BatcherSettings {
                timeout: Duration::from_secs(60),
                size_limit: 5_242_880,
                item_limit: 100_000,
            },
            None,
        )
        .collect()
        .await;
        assert_eq!(output.len(), 2);
        for metric in output {
            assert_eq!(metric.timestamp(), Some(timestamp));
            assert_eq!(metric.value(), &MetricValue::Counter { value: 3.0 });
        }
    }

    #[tokio::test(start_paused = true)]
    async fn separate_count_input_does_not_hold_the_legacy_request_batcher() {
        use std::sync::{Arc, Mutex};

        use chrono::TimeDelta;

        use crate::sinks::datadog::metrics::count_aggregation::aggregate_counts_with_clock;

        let timestamp = DateTime::from_timestamp(100, 0).unwrap();
        let wall = Arc::new(Mutex::new(timestamp));
        let current = Arc::clone(&wall);
        let count_settings = BatcherSettings {
            timeout: Duration::from_millis(250),
            size_limit: 5_242_880,
            item_limit: 1,
        };
        let counts = aggregate_counts_with_clock(
            stream::iter([create_counter("count", 3.0), create_counter("count", 5.0)]),
            count_settings,
            CountAggregationConfig::default(),
            move || *current.lock().unwrap(),
        );
        let mut count_batches = batch_metrics(Box::pin(counts), count_settings, true);
        assert!(count_batches.next().now_or_never().is_none());

        // This input represents independent ingress, not another branch of a shared source.
        let input = stream::iter(
            [
                create_counter("rate", 3.0).with_interval_ms(NonZeroU32::new(1_000)),
                create_gauge("gauge", 4.0),
            ]
            .map(|metric| Event::Metric(metric.with_timestamp(Some(timestamp)))),
        )
        .chain(stream::once(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Event::Metric(
                create_counter("rate", 5.0)
                    .with_interval_ms(NonZeroU32::new(1_000))
                    .with_timestamp(Some(timestamp)),
            )
        }))
        .boxed();
        let settings = BatcherSettings {
            item_limit: 3,
            ..count_settings
        };
        let metrics = super::prepare_metrics(input, settings, None);
        let mut batches = batch_metrics(metrics, settings, false);
        let before = tokio::time::Instant::now();
        let batch = batches.next().await.unwrap();
        assert_eq!(
            tokio::time::Instant::now() - before,
            Duration::from_millis(20)
        );
        let batch = sort_and_collapse_counters_by_series_and_timestamp(batch, false);
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0].value(), &MetricValue::Counter { value: 8.0 });
        assert_eq!(batch[1].value(), &MetricValue::Gauge { value: 4.0 });

        *wall.lock().unwrap() = timestamp + TimeDelta::seconds(1);
        tokio::time::advance(Duration::from_secs(1)).await;
        let first = count_batches.next().await.unwrap();
        assert_eq!(first[0].value(), &MetricValue::Counter { value: 3.0 });
        assert!(count_batches.next().now_or_never().is_none());
        *wall.lock().unwrap() = timestamp + TimeDelta::seconds(2);
        tokio::time::advance(Duration::from_secs(1)).await;
        let second = count_batches.next().await.unwrap();
        assert_eq!(second[0].value(), &MetricValue::Counter { value: 5.0 });
        assert_eq!(count_batches.next().await, None);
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
    fn collapse_does_not_reorder_gauges_by_interval() {
        let timestamp = Utc::now();
        let input = vec![
            create_gauge("requests", 3.0)
                .with_timestamp(Some(timestamp))
                .with_interval_ms(NonZeroU32::new(2_000)),
            create_gauge("requests", 5.0)
                .with_timestamp(Some(timestamp))
                .with_interval_ms(NonZeroU32::new(1_000)),
        ];
        let output = sort_and_collapse_counters_by_series_and_timestamp(input.clone(), false);
        assert_eq!(output, input);
    }

    #[test]
    fn collapse_keeps_counts_and_encoded_rate_intervals_separate() {
        for (input, expected, interval_divisor, modes) in [
            (
                vec![(0, 3.0), (1_000, 10.0), (2_000, 20.0), (0, 4.0)],
                [(None, 7.0), (Some(1_000), 10.0), (Some(2_000), 20.0)],
                1,
                &[false][..],
            ),
            (
                vec![
                    (0, 3.0),
                    (1_000, 10.0),
                    (1_100, 20.0),
                    (1_500, 30.0),
                    (1_900, 40.0),
                    (2_000, 50.0),
                ],
                [(None, 3.0), (Some(1), 100.0), (Some(2), 50.0)],
                1_000,
                &[false, true][..],
            ),
        ] {
            let timestamp = Utc::now();
            let input: Vec<_> = input
                .into_iter()
                .map(|(interval, value)| {
                    create_counter("requests", value)
                        .with_timestamp(Some(timestamp))
                        .with_interval_ms(NonZeroU32::new(interval))
                })
                .collect();
            for &enabled in modes {
                let output =
                    sort_and_collapse_counters_by_series_and_timestamp(input.clone(), enabled);
                assert_eq!(output.len(), expected.len());
                for (metric, (interval, value)) in output.iter().zip(expected) {
                    assert_eq!(
                        metric
                            .interval_ms()
                            .map(|interval| interval.get() / interval_divisor),
                        interval
                    );
                    assert_eq!(metric.value(), &MetricValue::Counter { value });
                }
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
