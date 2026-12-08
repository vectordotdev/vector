use std::{
    collections::{HashMap, hash_map::Entry},
    sync::Arc,
    time::Duration,
};

use async_stream::stream;
use chrono::{DateTime, TimeDelta, Utc};
use futures_util::{Stream, StreamExt as _, pin_mut};
use tokio::time::{Instant, sleep_until};
use vector_lib::{
    ByteSizeOf,
    event::{EventFinalizer, Metric, MetricKind, MetricValue, metric::MetricSeries},
    stream::BatcherSettings,
};

type CountKey = (Option<Arc<str>>, MetricSeries);

#[derive(Default)]
struct CountBucket {
    metrics: HashMap<CountKey, Metric>,
    bytes: usize,
    events: usize,
}

impl CountBucket {
    const fn is_full(&self, limits: BatcherSettings) -> bool {
        self.bytes >= limits.size_limit || self.events >= limits.item_limit
    }

    fn push(&mut self, mut metric: Metric, timestamp: DateTime<Utc>) {
        metric.data_mut().time.timestamp = Some(timestamp);
        self.events += 1;
        // EventFinalizers deliberately reports zero through ByteSizeOf. Charge retained finalizers
        // separately even when the data folds into an existing series.
        self.bytes += metric.metadata().finalizers().len()
            * (size_of::<Arc<EventFinalizer>>() + size_of::<EventFinalizer>());
        let key = (metric.metadata().datadog_api_key(), metric.series().clone());
        match self.metrics.entry(key) {
            Entry::Vacant(entry) => {
                // The key owns a second copy of the series. As in the existing batcher, a single
                // oversized metric must be admitted so an empty buffer cannot deadlock.
                self.bytes += metric.size_of() + entry.key().1.size_of();
                entry.insert(metric);
            }
            Entry::Occupied(mut entry) => {
                if let (MetricValue::Counter { value: total }, MetricValue::Counter { value }) =
                    (entry.get_mut().value_mut(), metric.value())
                {
                    *total += value;
                }
                entry
                    .get_mut()
                    .metadata_mut()
                    .merge_finalizers(metric.metadata_mut().take_finalizers());
            }
        }
    }

    fn drain(&mut self) -> impl Iterator<Item = Metric> + use<'_> {
        self.bytes = 0;
        self.events = 0;
        self.metrics.drain().map(|(_, metric)| metric)
    }
}

/// Emit each COUNT series at most once per processing-time second, before size-based batching.
///
/// The clock is anchored to UTC once, then advanced monotonically. Source timestamps, including
/// absent, late, or future timestamps, do not reopen emitted seconds. This is an opt-in receipt-time
/// policy, not event-time aggregation. The watermark is process-local; forced termination and
/// backward wall-clock changes spanning restarts require separate source/durability guarantees.
pub(super) fn aggregate_counts(
    input: impl Stream<Item = Metric> + Send,
    limits: BatcherSettings,
) -> impl Stream<Item = Metric> + Send {
    aggregate_counts_at(input, limits, Utc::now())
}

/// Panics if subsecond nanoseconds exceed one second or elapsed time exceeds Chrono's range.
fn aggregate_counts_at(
    input: impl Stream<Item = Metric> + Send,
    limits: BatcherSettings,
    now: DateTime<Utc>,
) -> impl Stream<Item = Metric> + Send {
    let fraction = Duration::from_nanos(u64::from(now.timestamp_subsec_nanos()));
    let mut timestamp = now - TimeDelta::nanoseconds(i64::from(now.timestamp_subsec_nanos()));
    let mut deadline = Instant::now()
        + Duration::from_secs(1)
            .checked_sub(fraction)
            .expect("subsecond nanoseconds do not exceed one second");

    stream! {
        pin_mut!(input);
        let mut bucket = CountBucket::default();
        let mut input_done = false;
        loop {
            tokio::select! {
                // A continuously ready source must not keep the current second open forever.
                biased;
                () = sleep_until(deadline) => {
                    for metric in bucket.drain() {
                        yield metric;
                    }
                    if input_done {
                        break;
                    }
                    // Downstream backpressure may span several seconds. Close the old bucket once
                    // and skip empty elapsed windows instead of reopening it or bursting ticks.
                    let seconds = Instant::now().duration_since(deadline).as_secs() + 1;
                    timestamp += TimeDelta::seconds(
                        i64::try_from(seconds).expect("elapsed seconds fit in i64"),
                    );
                    deadline += Duration::from_secs(seconds);
                }
                metric = input.next(), if !input_done && !bucket.is_full(limits) => {
                    match metric {
                        Some(metric)
                            if metric.kind() == MetricKind::Incremental
                                && metric.interval_ms().is_none()
                                && matches!(metric.value(), MetricValue::Counter { .. }) =>
                        {
                            bucket.push(metric, timestamp);
                        }
                        Some(metric) => yield metric,
                        None if bucket.metrics.is_empty() => break,
                        // Wait for the second to close before normal shutdown. A sequential
                        // same-pod restart must not export a second partial COUNT for this second.
                        None => input_done = true,
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{num::NonZeroU32, sync::Arc, time::Duration};

    use chrono::{DateTime, TimeDelta, Utc};
    use futures::{FutureExt as _, StreamExt as _, channel::mpsc, stream};
    use tokio::time::{Instant, advance};
    use vector_lib::{
        event::{
            BatchNotifier, BatchStatus, EventStatus, Metric, MetricKind, MetricValue,
            metric::MetricSketch,
        },
        metric_tags,
        metrics::AgentDDSketch,
        stream::BatcherSettings,
    };

    use super::{CountBucket, aggregate_counts_at};

    fn start() -> DateTime<Utc> {
        DateTime::from_timestamp(100, 0).unwrap()
    }

    fn limits() -> BatcherSettings {
        BatcherSettings {
            timeout: Duration::from_secs(2),
            size_limit: 5_242_880,
            item_limit: 100_000,
        }
    }

    fn count(value: f64) -> Metric {
        Metric::new(
            "requests",
            MetricKind::Incremental,
            MetricValue::Counter { value },
        )
    }

    #[tokio::test(start_paused = true)]
    async fn signed_counts_and_zero_share_one_closed_second() {
        let input = stream::iter([count(3.0), count(-2.0), count(0.0)]);
        let output: Vec<_> = aggregate_counts_at(input, limits(), start())
            .collect()
            .await;

        assert_eq!(output, vec![count(1.0).with_timestamp(Some(start()))]);
        assert_eq!(output[0].interval_ms(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn duplicate_series_do_not_flush_at_the_unaggregated_byte_limit() {
        let tags = metric_tags!("large" => "x".repeat(8_000));
        let input = stream::iter((0..2_000).map(|_| count(1.0).with_tags(Some(tags.clone()))));
        let output: Vec<_> = aggregate_counts_at(input, limits(), start())
            .collect()
            .await;

        assert_eq!(output.len(), 1);
        assert_eq!(output[0].value(), &MetricValue::Counter { value: 2_000.0 });
        assert_eq!(output[0].timestamp(), Some(start()));
    }

    #[tokio::test(start_paused = true)]
    async fn event_limit_backpressures_without_reopening_a_second() {
        let mut limits = limits();
        limits.item_limit = 2;
        let input = stream::iter([count(3.0), count(5.0), count(7.0)]);
        let output: Vec<_> = aggregate_counts_at(input, limits, start()).collect().await;

        assert_eq!(
            output,
            vec![
                count(8.0).with_timestamp(Some(start())),
                count(7.0).with_timestamp(Some(start() + TimeDelta::seconds(1))),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn oversized_singleton_backpressures_until_the_next_second() {
        let mut limits = limits();
        limits.size_limit = 1;
        let input = stream::iter([count(3.0), count(5.0)]);
        let output: Vec<_> = aggregate_counts_at(input, limits, start()).collect().await;

        assert_eq!(
            output,
            vec![
                count(3.0).with_timestamp(Some(start())),
                count(5.0).with_timestamp(Some(start() + TimeDelta::seconds(1))),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn normal_eof_waits_for_the_open_second_to_close() {
        let now = start() + TimeDelta::milliseconds(250);
        let mut output = Box::pin(aggregate_counts_at(
            stream::iter([count(1.0)]),
            limits(),
            now,
        ));

        assert!(output.next().now_or_never().is_none());
        advance(Duration::from_millis(749)).await;
        assert!(output.next().now_or_never().is_none());
        advance(Duration::from_millis(1)).await;
        assert_eq!(
            output.next().await,
            Some(count(1.0).with_timestamp(Some(start())))
        );
        assert_eq!(output.next().await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn empty_eof_does_not_wait() {
        let before = Instant::now();
        let output: Vec<_> = aggregate_counts_at(stream::empty(), limits(), start())
            .collect()
            .await;

        assert_eq!(output, [] as [Metric; 0]);
        assert_eq!(Instant::now(), before);
    }

    #[tokio::test(start_paused = true)]
    async fn source_timestamps_do_not_reopen_closed_seconds() {
        let (sender, input) = mpsc::unbounded();
        let mut output = Box::pin(aggregate_counts_at(input, limits(), start()));
        let late = start() - TimeDelta::seconds(10);
        sender
            .unbounded_send(count(2.0).with_timestamp(Some(late)))
            .unwrap();
        assert!(output.next().now_or_never().is_none());
        advance(Duration::from_secs(1)).await;
        assert_eq!(
            output.next().await,
            Some(count(2.0).with_timestamp(Some(start())))
        );

        sender
            .unbounded_send(count(3.0).with_timestamp(Some(late)))
            .unwrap();
        drop(sender);
        assert!(output.next().now_or_never().is_none());
        advance(Duration::from_secs(1)).await;
        assert_eq!(
            output.next().await,
            Some(count(3.0).with_timestamp(Some(start() + TimeDelta::seconds(1))))
        );
        assert_eq!(output.next().await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn missed_ticks_close_once_and_skip_empty_seconds() {
        let (sender, input) = mpsc::unbounded();
        let mut output = Box::pin(aggregate_counts_at(input, limits(), start()));
        sender.unbounded_send(count(2.0)).unwrap();
        assert!(output.next().now_or_never().is_none());
        advance(Duration::from_secs(5)).await;
        assert_eq!(
            output.next().await,
            Some(count(2.0).with_timestamp(Some(start())))
        );

        sender.unbounded_send(count(3.0)).unwrap();
        drop(sender);
        assert!(output.next().now_or_never().is_none());
        advance(Duration::from_secs(1)).await;
        assert_eq!(
            output.next().await,
            Some(count(3.0).with_timestamp(Some(start() + TimeDelta::seconds(5))))
        );
        assert_eq!(output.next().await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn merged_finalizers_wait_for_the_output_delivery_status() {
        let (batch, mut receiver) = BatchNotifier::new_with_receiver();
        let input = stream::iter([
            count(3.0).with_batch_notifier(&batch),
            count(5.0).with_batch_notifier(&batch),
        ]);
        drop(batch);
        let mut output = Box::pin(aggregate_counts_at(input, limits(), start()));
        assert!(output.next().now_or_never().is_none());
        assert!((&mut receiver).now_or_never().is_none());
        advance(Duration::from_secs(1)).await;
        let metric = output.next().await.unwrap();
        assert_eq!(metric.value(), &MetricValue::Counter { value: 8.0 });
        assert_eq!(metric.metadata().finalizers().len(), 2);
        assert!((&mut receiver).now_or_never().is_none());
        metric.metadata().update_status(EventStatus::Delivered);
        drop(metric);
        assert_eq!(receiver.await, BatchStatus::Delivered);
        assert_eq!(output.next().await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn finalizer_bytes_apply_backpressure_for_a_single_series() {
        let (input, receivers): (Vec<_>, Vec<_>) = (0..4)
            .map(|_| {
                let (batch, receiver) = BatchNotifier::new_with_receiver();
                (count(1.0).with_batch_notifier(&batch), receiver)
            })
            .unzip();
        let mut estimate = CountBucket::default();
        estimate.push(input[0].clone(), start());
        let one_finalizer_bytes = estimate.bytes;
        estimate.push(input[1].clone(), start());
        assert!(estimate.bytes > one_finalizer_bytes);
        let mut limits = limits();
        limits.size_limit = estimate.bytes;
        drop(estimate);

        let output: Vec<_> = aggregate_counts_at(stream::iter(input), limits, start())
            .collect()
            .await;
        assert_eq!(output.len(), 2);
        for (second, metric) in output.iter().enumerate() {
            assert_eq!(metric.value(), &MetricValue::Counter { value: 2.0 });
            assert_eq!(
                metric.timestamp(),
                Some(start() + TimeDelta::seconds(i64::try_from(second).unwrap()))
            );
            assert_eq!(metric.metadata().finalizers().len(), 2);
            metric.metadata().update_status(EventStatus::Delivered);
        }
        drop(output);
        for receiver in receivers {
            assert_eq!(receiver.await, BatchStatus::Delivered);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn api_keys_and_replica_tags_remain_distinct() {
        let mut input = Vec::new();
        for (api_key, uid, value) in [
            ("a", "one", 1.0),
            ("a", "two", 2.0),
            ("b", "one", 4.0),
            ("a", "one", 8.0),
        ] {
            let mut metric = count(value).with_tags(Some(metric_tags!("collector_uid" => uid)));
            metric
                .metadata_mut()
                .set_datadog_api_key(Arc::from(api_key));
            input.push(metric);
        }
        let output: Vec<_> = aggregate_counts_at(stream::iter(input), limits(), start())
            .collect()
            .await;
        let mut actual: Vec<_> = output
            .iter()
            .map(|metric| {
                let MetricValue::Counter { value } = metric.value() else {
                    unreachable!()
                };
                (
                    metric.metadata().datadog_api_key().unwrap().to_string(),
                    metric
                        .tags()
                        .unwrap()
                        .get("collector_uid")
                        .unwrap()
                        .to_owned(),
                    *value,
                )
            })
            .collect();
        actual.sort_by(|left, right| (&left.0, &left.1).cmp(&(&right.0, &right.1)));
        assert_eq!(
            actual,
            vec![
                ("a".into(), "one".into(), 9.0),
                ("a".into(), "two".into(), 2.0),
                ("b".into(), "one".into(), 4.0)
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn rates_and_other_metric_types_pass_through_unchanged() {
        let timestamp = start() - TimeDelta::seconds(20);
        let input = vec![
            count(3.0).with_interval_ms(NonZeroU32::new(1_000)),
            Metric::new(
                "gauge",
                MetricKind::Absolute,
                MetricValue::Gauge { value: 4.0 },
            ),
            Metric::new(
                "set",
                MetricKind::Incremental,
                MetricValue::Set {
                    values: ["a".into()].into(),
                },
            ),
            Metric::new(
                "counter",
                MetricKind::Absolute,
                MetricValue::Counter { value: 5.0 },
            ),
            Metric::new(
                "sketch",
                MetricKind::Incremental,
                MetricValue::Sketch {
                    sketch: MetricSketch::AgentDDSketch(AgentDDSketch::with_agent_defaults()),
                },
            ),
        ]
        .into_iter()
        .map(|metric| metric.with_timestamp(Some(timestamp)))
        .collect::<Vec<_>>();
        let before = Instant::now();
        let output: Vec<_> = aggregate_counts_at(stream::iter(input.clone()), limits(), start())
            .collect()
            .await;
        assert_eq!(output, input);
        assert_eq!(Instant::now(), before);
    }
}
