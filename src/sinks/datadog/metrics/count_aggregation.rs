use std::{
    cmp::Ordering,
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
    config::log_schema,
    event::{
        DatadogMetricOriginMetadata, EventFinalizer, EventStatus, Metric, MetricKind, MetricValue,
    },
    internal_event::emit,
    stream::BatcherSettings,
};

use super::encoder::{
    ORIGIN_PRODUCT_VALUE, SeriesTags, generate_origin_metadata, get_namespaced_name,
    split_series_tags,
};
use super::tag_normalization::normalize_tags;
use crate::{
    common::datadog::DATADOG_ORIGIN_METRIC_TYPE_NO_INDEX,
    internal_events::DatadogMetricsEncodingError,
};

#[derive(Default)]
pub(super) struct CountAggregationConfig {
    pub(super) default_namespace: Option<Arc<str>>,
    pub(super) default_api_key: Option<Arc<str>>,
}

pub(super) fn is_count(metric: &Metric) -> bool {
    metric.kind() == MetricKind::Incremental
        && metric.interval_ms().is_none()
        && matches!(metric.value(), MetricValue::Counter { .. })
}

// EventFinalizers reports zero through ByteSizeOf, even while its allocations remain retained.
pub(super) fn retained_finalizer_bytes(metric: &Metric) -> usize {
    metric.metadata().finalizers().len()
        * (size_of::<Arc<EventFinalizer>>() + size_of::<EventFinalizer>())
}

#[derive(Eq, Hash, PartialEq)]
struct CountKey {
    api_key: Option<Arc<str>>,
    name: String,
    tags: Vec<String>,
    resources: Vec<(String, String)>,
}

impl ByteSizeOf for CountKey {
    fn allocated_bytes(&self) -> usize {
        self.api_key.as_ref().map_or(0, |key| key.len())
            + self.name.allocated_bytes()
            + self.tags.allocated_bytes()
            + self.resources.capacity() * size_of::<(String, String)>()
            + self
                .resources
                .iter()
                .map(|(kind, name)| kind.allocated_bytes() + name.allocated_bytes())
                .sum::<usize>()
    }
}

#[derive(Default)]
struct CountBucket {
    config: CountAggregationConfig,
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
        let finalizer_bytes = retained_finalizer_bytes(&metric);
        let SeriesTags {
            tags,
            mut resources,
            ..
        } = split_series_tags(&metric, log_schema());
        // The COUNT encoder uses this same standard tag form after extracting reserved roles.
        let tags = normalize_tags(tags);
        // Forwarding decoders select the last host/device resource. Canonicalize earlier values
        // without changing that selection or discarding resources.
        resources.sort_by(|left, right| {
            if left.0 == right.0 && matches!(left.0.as_str(), "host" | "device") {
                Ordering::Equal
            } else {
                left.cmp(right)
            }
        });
        for group in resources.chunk_by_mut(|left, right| left.0 == right.0) {
            if let Some((last, earlier)) = group.split_last_mut()
                && matches!(last.0.as_str(), "host" | "device")
            {
                earlier.sort_unstable();
            }
        }
        let key = CountKey {
            api_key: metric
                .metadata()
                .datadog_api_key()
                .or_else(|| self.config.default_api_key.clone()),
            name: get_namespaced_name(&metric, &self.config.default_namespace),
            tags,
            resources,
        };
        match self.metrics.entry(key) {
            Entry::Vacant(entry) => {
                // The key owns the encoded series identity. As in the existing batcher, a single
                // oversized metric must be admitted so an empty buffer cannot deadlock.
                self.bytes += metric.size_of() + entry.key().size_of();
                entry.insert(metric);
            }
            Entry::Occupied(mut entry) => {
                let aggregate = entry.get_mut();
                if aggregate
                    .metadata()
                    .datadog_metric_unit()
                    .filter(|unit| !unit.is_empty())
                    != metric
                        .metadata()
                        .datadog_metric_unit()
                        .filter(|unit| !unit.is_empty())
                {
                    metric.metadata().update_status(EventStatus::Rejected);
                    emit(DatadogMetricsEncodingError {
                        reason: "COUNT unit does not match the current aggregation bucket.",
                        error_code: "conflicting_units",
                        dropped_events: 1,
                    });
                    return;
                }
                if let (MetricValue::Counter { value: total }, MetricValue::Counter { value }) =
                    (aggregate.value_mut(), metric.value())
                {
                    *total += value;
                }
                if metric
                    .metadata()
                    .datadog_origin_metadata()
                    .and_then(DatadogMetricOriginMetadata::metric_type)
                    == Some(DATADOG_ORIGIN_METRIC_TYPE_NO_INDEX)
                {
                    let origin = generate_origin_metadata(
                        aggregate.metadata().datadog_origin_metadata(),
                        aggregate.metadata().source_type(),
                        *ORIGIN_PRODUCT_VALUE,
                    )
                    // Preserve unknown attribution instead of introducing a Vector origin.
                    .unwrap_or_else(|| DatadogMetricOriginMetadata::new(Some(0), Some(0), Some(0)))
                    .with_metric_type(Some(DATADOG_ORIGIN_METRIC_TYPE_NO_INDEX));
                    let metadata = aggregate.metadata_mut();
                    *metadata = std::mem::take(metadata).with_origin_metadata(origin);
                }
                aggregate
                    .metadata_mut()
                    .merge_finalizers(metric.metadata_mut().take_finalizers());
            }
        }
        self.events += 1;
        self.bytes += finalizer_bytes;
    }

    fn drain(&mut self) -> impl Iterator<Item = Metric> + use<'_> {
        self.bytes = 0;
        self.events = 0;
        self.metrics.drain().map(|(_, metric)| metric)
    }
}

/// Emit each COUNT series at most once per processing-time second, before size-based batching.
///
/// Only untimestamped incremental COUNTs are accepted. When UTC moves backwards, the open
/// bucket waits for its second to close again, applying the configured memory limits meanwhile.
/// The watermark is process-local; forced termination and restarts need separate guarantees.
pub(super) fn aggregate_counts(
    input: impl Stream<Item = Metric> + Send,
    limits: BatcherSettings,
    config: CountAggregationConfig,
) -> impl Stream<Item = Metric> + Send {
    aggregate_counts_with_clock(input, limits, config, Utc::now)
}

/// Panics if subsecond nanoseconds exceed one second or timestamps exceed Chrono's range.
pub(super) fn aggregate_counts_with_clock(
    input: impl Stream<Item = Metric> + Send,
    limits: BatcherSettings,
    config: CountAggregationConfig,
    mut clock: impl FnMut() -> DateTime<Utc> + Send,
) -> impl Stream<Item = Metric> + Send {
    let now = clock();
    let mut timestamp = now - TimeDelta::nanoseconds(i64::from(now.timestamp_subsec_nanos()));
    let mut deadline = next_second_deadline(now);

    stream! {
        pin_mut!(input);
        let mut bucket = CountBucket { config, ..CountBucket::default() };
        let mut last_emitted_timestamp = None;
        let mut input_done = false;
        loop {
            tokio::select! {
                // A continuously ready source must not keep the current second open forever.
                biased;
                () = sleep_until(deadline) => {
                    let now = clock();
                    let wall_timestamp = now - TimeDelta::nanoseconds(i64::from(now.timestamp_subsec_nanos()));
                    if !bucket.metrics.is_empty() && wall_timestamp <= timestamp {
                        // A clock rollback must not continually push subsequent COUNTs into the
                        // future. Keep the bounded bucket until UTC has closed its window.
                        deadline = next_second_deadline(now);
                        continue;
                    }
                    if !bucket.metrics.is_empty() {
                        last_emitted_timestamp = Some(timestamp);
                    }
                    for metric in bucket.drain() {
                        yield metric;
                    }
                    if input_done {
                        break;
                    }
                    // Empty windows need no protection after a clock correction.
                    timestamp = last_emitted_timestamp.map_or(wall_timestamp, |last| {
                        wall_timestamp.max(last + TimeDelta::seconds(1))
                    });
                    deadline = next_second_deadline(now);
                }
                metric = input.next(), if !input_done && !bucket.is_full(limits) => {
                    match metric {
                        Some(metric) if is_count(&metric) && metric.timestamp().is_none() => {
                            if bucket.metrics.is_empty() {
                                let now = clock();
                                let wall_timestamp = now - TimeDelta::nanoseconds(i64::from(now.timestamp_subsec_nanos()));
                                timestamp = last_emitted_timestamp.map_or(wall_timestamp, |last| {
                                    wall_timestamp.max(last + TimeDelta::seconds(1))
                                });
                                deadline = next_second_deadline(now);
                            }
                            bucket.push(metric, timestamp);
                            tokio::task::consume_budget().await;
                        }
                        Some(metric) => {
                            metric.metadata().update_status(EventStatus::Rejected);
                            emit(DatadogMetricsEncodingError {
                                reason: "COUNT aggregation requires untimestamped incremental interval-less counters.",
                                error_code: "unsupported_count_input",
                                dropped_events: 1,
                            });
                            tokio::task::consume_budget().await;
                        }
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

fn next_second_deadline(now: DateTime<Utc>) -> Instant {
    let fraction = Duration::from_nanos(u64::from(now.timestamp_subsec_nanos()));
    Instant::now()
        + Duration::from_secs(1)
            .checked_sub(fraction)
            .expect("subsecond nanoseconds do not exceed one second")
}

#[cfg(test)]
mod tests {
    use std::{
        num::NonZeroU32,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use chrono::{DateTime, TimeDelta, Utc};
    use datadog_proto::{agentpayload as ddmetric_proto, metrics_v3};
    use futures::{FutureExt as _, Stream, StreamExt as _, channel::mpsc, stream};
    use prost::Message;
    use tokio::time::{Instant, advance};
    use vector_common::decompression::CappedDecoder;
    use vector_lib::{
        config::log_schema,
        event::{
            BatchNotifier, BatchStatus, DatadogMetricOriginMetadata, EventMetadata, EventStatus,
            Metric, MetricKind, MetricValue, metric::MetricSketch,
        },
        metric_tags,
        metrics::AgentDDSketch,
        stream::BatcherSettings,
    };

    use super::{CountAggregationConfig, CountBucket, aggregate_counts_with_clock};
    use crate::{
        common::datadog::DATADOG_ORIGIN_METRIC_TYPE_NO_INDEX,
        sinks::datadog::metrics::{
            config::{DatadogMetricsEndpoint, SeriesApiVersion},
            encoder::{DatadogMetricsEncoder, split_series_tags},
            encoder_v3::DatadogMetricsV3Encoder,
        },
    };

    fn aggregate_counts_at(
        input: impl Stream<Item = Metric> + Send,
        limits: BatcherSettings,
        now: DateTime<Utc>,
    ) -> impl Stream<Item = Metric> + Send {
        let origin = Instant::now();
        aggregate_counts_with_clock(
            input,
            limits,
            CountAggregationConfig::default(),
            move || now + TimeDelta::from_std(origin.elapsed()).unwrap(),
        )
    }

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

    #[test]
    fn intake_normalized_tag_aliases_share_one_count_bucket() {
        for (first, second) in [
            (metric_tags!("env" => "Prod"), metric_tags!("env" => "prod")),
            (
                metric_tags!("Zone@Name" => "West__A"),
                metric_tags!("zone_name" => "west_a"),
            ),
            (
                metric_tags!("env" => format!("{}a", "x".repeat(196))),
                metric_tags!("env" => format!("{}b", "x".repeat(196))),
            ),
        ] {
            for reverse in [false, true] {
                let inputs = if reverse {
                    [&second, &first]
                } else {
                    [&first, &second]
                };
                let mut bucket = CountBucket::default();
                for (tags, value) in inputs.into_iter().zip([3.0, 5.0]) {
                    bucket.push(count(value).with_tags(Some(tags.clone())), start());
                }
                let output: Vec<_> = bucket.drain().collect();
                assert_eq!(
                    output.len(),
                    1,
                    "backend-equivalent tags must share a bucket"
                );
                assert_eq!(output[0].tags(), Some(inputs[0]));
                assert_wire_count_metadata(&output[0], false, "", [0; 3]);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn oversized_raw_tag_alias_does_not_poison_a_valid_count() {
        let oversized = metric_tags!("env" => "x".repeat(5_242_881));
        let valid = metric_tags!("env" => "x".repeat(196));
        for reverse in [false, true] {
            let tags = if reverse {
                [&valid, &oversized]
            } else {
                [&oversized, &valid]
            };
            let (notifier, receiver) = BatchNotifier::new_with_receiver();
            let input = tags
                .into_iter()
                .zip([3.0, 5.0])
                .map(|(tags, value)| {
                    count(value)
                        .with_tags(Some(tags.clone()))
                        .with_batch_notifier(&notifier)
                })
                .collect::<Vec<_>>();
            drop(notifier);
            let settings = BatcherSettings {
                size_limit: 16 * 1_024 * 1_024,
                ..limits()
            };
            let output: Vec<_> = aggregate_counts_at(stream::iter(input), settings, start())
                .collect()
                .await;
            assert_eq!(output.len(), 1);
            assert_wire_count_metadata(&output[0], false, "", [0; 3]);
            output[0].metadata().update_status(EventStatus::Delivered);
            drop(output);
            assert_eq!(receiver.await, BatchStatus::Delivered);
        }
    }

    #[test]
    fn encoded_name_aliases_share_a_count_bucket() {
        let mut bucket = CountBucket::default();
        bucket.push(count(3.0).with_namespace(Some("app")), start());
        bucket.push(
            Metric::new(
                "app.requests",
                MetricKind::Incremental,
                MetricValue::Counter { value: 5.0 },
            ),
            start(),
        );
        let output: Vec<_> = bucket.drain().collect();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].value(), &MetricValue::Counter { value: 8.0 });
    }

    #[test]
    fn conflicting_host_and_device_resources_preserve_wire_order() {
        for kind in ["host", "device"] {
            for reverse in [false, true] {
                let mut input = [
                    count(3.0).with_tags(Some(metric_tags!(
                        kind => "first",
                        format!("resource.{kind}") => "second",
                    ))),
                    count(5.0).with_tags(Some(metric_tags!(
                        kind => "second",
                        format!("resource.{kind}") => "first",
                    ))),
                ];
                if reverse {
                    input.reverse();
                }
                let mut bucket = CountBucket::default();
                for metric in input {
                    bucket.push(metric, start());
                }
                let output: Vec<_> = bucket.drain().collect();
                assert_eq!(output.len(), 2, "resource kind: {kind}");
                let mut actual: Vec<_> = output
                    .iter()
                    .map(|metric| {
                        let MetricValue::Counter { value } = metric.value() else {
                            unreachable!()
                        };
                        let resources = split_series_tags(metric, log_schema()).resources;
                        let host = resources
                            .into_iter()
                            .rfind(|(resource_kind, _)| resource_kind == kind)
                            .unwrap()
                            .1;
                        (host, *value)
                    })
                    .collect();
                actual.sort_by(|left, right| left.0.cmp(&right.0));
                assert_eq!(
                    actual,
                    [("first".to_owned(), 5.0), ("second".to_owned(), 3.0)]
                );
            }
        }
    }

    #[test]
    fn equivalent_host_and_device_resource_prefixes_share_a_count_bucket() {
        for kind in ["host", "device"] {
            for reverse in [false, true] {
                let mut input = [(["a", "b", "c"], 3.0), (["b", "a", "c"], 5.0)];
                if reverse {
                    input.reverse();
                }
                let mut bucket = CountBucket::default();
                let mut expected_resources = None;
                for (resources, value) in input {
                    let mut tags = metric_tags!();
                    for resource in resources {
                        tags.insert(format!("resource.{kind}"), resource);
                    }
                    let metric = count(value).with_tags(Some(tags));
                    expected_resources
                        .get_or_insert_with(|| split_series_tags(&metric, log_schema()).resources);
                    bucket.push(metric, start());
                }
                let output: Vec<_> = bucket.drain().collect();
                assert_eq!(output.len(), 1, "resource kind: {kind}");
                assert_eq!(output[0].value(), &MetricValue::Counter { value: 8.0 });
                let resources = split_series_tags(&output[0], log_schema()).resources;
                assert_eq!(resources, expected_resources.unwrap());
                assert_eq!(
                    resources
                        .iter()
                        .rfind(|(resource_kind, _)| resource_kind == kind)
                        .map(|(_, name)| name.as_str()),
                    Some("c")
                );
            }
        }
    }

    #[test]
    fn generic_resource_value_order_shares_a_count_bucket() {
        let mut bucket = CountBucket::default();
        for (resources, value) in [(["first", "second"], 3.0), (["second", "first"], 5.0)] {
            let mut tags = metric_tags!();
            for resource in resources {
                tags.insert("resource.container".into(), resource);
            }
            bucket.push(count(value).with_tags(Some(tags)), start());
        }
        let output: Vec<_> = bucket.drain().collect();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].value(), &MetricValue::Counter { value: 8.0 });
    }

    fn encoded_v2_series(metric: &Metric) -> ddmetric_proto::metric_payload::MetricSeries {
        let mut encoder =
            DatadogMetricsEncoder::new(DatadogMetricsEndpoint::Series(SeriesApiVersion::V2), None);
        encoder.set_normalize_series_tags(true);
        assert!(encoder.try_encode(metric.clone()).unwrap().is_none());
        let (result, processed) = encoder.finish().unwrap();
        assert_eq!(processed.len(), 1);
        let payload = CappedDecoder::zstd(result.into_payload().as_ref())
            .and_then(CappedDecoder::decompress)
            .unwrap();
        let mut payload = ddmetric_proto::MetricPayload::decode(payload.as_slice()).unwrap();
        assert_eq!(payload.series.len(), 1);
        payload.series.pop().unwrap()
    }

    fn wire_origin(metric: &Metric) -> [u32; 3] {
        let origin = encoded_v2_series(metric)
            .metadata
            .unwrap_or_default()
            .origin
            .unwrap_or_default();
        [
            origin.origin_product,
            origin.origin_category,
            origin.origin_service,
        ]
    }

    fn assert_wire_count_metadata(
        metric: &Metric,
        no_index: bool,
        source_type_name: &str,
        origin: [u32; 3],
    ) {
        let series = encoded_v2_series(metric);
        assert_eq!(series.points.len(), 1);
        assert_eq!(series.points[0].value, 8.0);
        assert_eq!(series.source_type_name, source_type_name);
        let unit = metric.metadata().datadog_metric_unit().unwrap_or_default();
        assert_eq!(series.unit, unit);
        assert_eq!(wire_origin(metric), origin);
        assert_eq!(
            series
                .metadata
                .unwrap_or_default()
                .origin
                .unwrap_or_default()
                .metric_type,
            if no_index {
                DATADOG_ORIGIN_METRIC_TYPE_NO_INDEX
            } else {
                0
            }
        );

        let mut encoder = DatadogMetricsV3Encoder::new(
            DatadogMetricsEndpoint::Series(SeriesApiVersion::V3),
            None,
        );
        encoder.set_normalize_series_tags(true);
        assert!(encoder.try_encode(metric.clone()).unwrap().is_none());
        let (result, processed) = encoder.finish().unwrap();
        assert_eq!(processed.len(), 1);
        let payload = CappedDecoder::zstd(result.into_payload().as_ref())
            .and_then(CappedDecoder::decompress)
            .unwrap();
        let data = metrics_v3::Payload::decode(payload.as_slice())
            .unwrap()
            .metric_data
            .unwrap();
        assert_eq!(data.types.len(), 1);
        assert_eq!(data.types[0] & 0x3f, 0x11);
        assert_eq!(data.types[0] & 0x100 != 0, no_index);
        assert_eq!(data.num_points, [1]);
        assert_eq!(data.vals_sint64, [8]);
        let expected_origin: Vec<_> = if origin == [0; 3] {
            Vec::new()
        } else {
            origin.map(|value| i32::try_from(value).unwrap()).to_vec()
        };
        assert_eq!(data.dict_origin_info, expected_origin);
        let mut expected_source = Vec::new();
        if !source_type_name.is_empty() {
            expected_source.push(u8::try_from(source_type_name.len()).unwrap());
            expected_source.extend_from_slice(source_type_name.as_bytes());
        }
        assert_eq!(data.dict_source_type_name, expected_source);
        let mut expected_unit = Vec::new();
        if !unit.is_empty() {
            expected_unit.push(u8::try_from(unit.len()).unwrap());
            expected_unit.extend_from_slice(unit.as_bytes());
        }
        assert_eq!(data.types[0] & 0x200 != 0, !unit.is_empty());
        assert_eq!(data.dict_unit_str, expected_unit);
    }

    #[test]
    fn matching_count_units_share_a_bucket_including_missing_and_empty() {
        for (first_unit, second_unit) in [
            (None, None),
            (Some(""), None),
            (None, Some("")),
            (Some("byte"), Some("byte")),
        ] {
            let mut bucket = CountBucket {
                config: CountAggregationConfig {
                    default_namespace: Some(Arc::from("app")),
                    ..CountAggregationConfig::default()
                },
                ..CountBucket::default()
            };
            for (value, unit, namespace) in
                [(3.0, first_unit, Some("app")), (5.0, second_unit, None)]
            {
                let mut metric = count(value).with_namespace(namespace);
                if let Some(unit) = unit {
                    metric.metadata_mut().set_datadog_metric_unit(unit);
                }
                bucket.push(metric, start());
            }
            let output: Vec<_> = bucket.drain().collect();
            assert_eq!(output.len(), 1);
            assert_eq!(output[0].metadata().datadog_metric_unit(), first_unit);
            assert_wire_count_metadata(&output[0], false, "", [0; 3]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn conflicting_unit_backlog_yields_before_it_is_drained() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        const BACKLOG: usize = 1_024;
        let processed = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&processed);
        let input = stream::iter((0..BACKLOG).map(|index| {
            let mut metric = count(1.0);
            metric
                .metadata_mut()
                .set_datadog_metric_unit(if index == 0 { "byte" } else { "millisecond" });
            metric
        }))
        .inspect(move |_| {
            observed.fetch_add(1, Ordering::Relaxed);
        });
        let mut limits = limits();
        limits.item_limit = 2;
        let mut output = Box::pin(aggregate_counts_at(input, limits, start()));

        assert!(output.next().now_or_never().is_none());
        let processed = processed.load(Ordering::Relaxed);
        assert!(processed > 0);
        assert!(
            processed < BACKLOG,
            "one poll processed all {processed} inputs"
        );
    }

    #[tokio::test]
    async fn conflicting_count_units_reject_only_the_incoming_contribution() {
        for (first_unit, conflicting_unit) in [
            (Some("byte"), Some("millisecond")),
            (Some("millisecond"), Some("byte")),
            (None, Some("byte")),
            (Some("byte"), None),
        ] {
            let (accepted_batch, mut accepted_receiver) = BatchNotifier::new_with_receiver();
            let (rejected_batch, rejected_receiver) = BatchNotifier::new_with_receiver();
            let mut first = count(3.0)
                .with_namespace(Some("app"))
                .with_batch_notifier(&accepted_batch);
            let mut third = count(5.0)
                .with_namespace(Some("app"))
                .with_batch_notifier(&accepted_batch);
            if let Some(unit) = first_unit {
                first.metadata_mut().set_datadog_metric_unit(unit);
                third.metadata_mut().set_datadog_metric_unit(unit);
            }
            let mut conflicting = count(10.0).with_batch_notifier(&rejected_batch);
            if let Some(unit) = conflicting_unit {
                conflicting.metadata_mut().set_datadog_metric_unit(unit);
            }
            *conflicting.metadata_mut() = std::mem::take(conflicting.metadata_mut())
                .with_origin_metadata(
                    DatadogMetricOriginMetadata::new(Some(90), Some(91), Some(92))
                        .with_metric_type(Some(DATADOG_ORIGIN_METRIC_TYPE_NO_INDEX)),
                );
            conflicting.replace_tag("source_type_name".to_owned(), "rejected".to_owned());
            drop(accepted_batch);
            drop(rejected_batch);
            let mut bucket = CountBucket {
                config: CountAggregationConfig {
                    default_namespace: Some(Arc::from("app")),
                    ..CountAggregationConfig::default()
                },
                ..CountBucket::default()
            };
            bucket.push(first, start());
            let retained = (bucket.events, bucket.bytes);
            bucket.push(conflicting, start());
            assert_eq!((bucket.events, bucket.bytes), retained);
            bucket.push(third, start());
            let output: Vec<_> = bucket.drain().collect();
            assert_eq!(output.len(), 1);
            assert_eq!(output[0].metadata().datadog_metric_unit(), first_unit);
            assert_eq!(output[0].metadata().finalizers().len(), 2);
            assert_wire_count_metadata(&output[0], false, "", [0; 3]);
            assert_eq!(rejected_receiver.await, BatchStatus::Rejected);
            assert!((&mut accepted_receiver).now_or_never().is_none());
            output[0].metadata().update_status(EventStatus::Delivered);
            drop(output);
            assert_eq!(accepted_receiver.await, BatchStatus::Delivered);
        }
    }

    #[tokio::test]
    async fn conflicting_count_units_reject_the_shared_input_batch() {
        let (batch, mut receiver) = BatchNotifier::new_with_receiver();
        let mut first = count(3.0).with_batch_notifier(&batch);
        first.metadata_mut().set_datadog_metric_unit("byte");
        let mut conflicting = count(5.0).with_batch_notifier(&batch);
        conflicting
            .metadata_mut()
            .set_datadog_metric_unit("millisecond");
        drop(batch);
        let mut bucket = CountBucket::default();
        bucket.push(first, start());
        bucket.push(conflicting, start());
        let output: Vec<_> = bucket.drain().collect();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].value(), &MetricValue::Counter { value: 3.0 });
        assert_eq!(output[0].metadata().finalizers().len(), 1);
        assert!((&mut receiver).now_or_never().is_none());
        output[0].metadata().update_status(EventStatus::Delivered);
        drop(output);
        assert_eq!(receiver.await, BatchStatus::Rejected);
    }

    #[test]
    fn no_index_wins_for_count_aliases_in_both_arrival_orders() {
        for first_hidden in [false, true] {
            for second_hidden in [false, true] {
                let mut bucket = CountBucket {
                    config: CountAggregationConfig {
                        default_namespace: Some(Arc::from("app")),
                        ..CountAggregationConfig::default()
                    },
                    ..CountBucket::default()
                };
                for (value, hidden, namespace) in
                    [(3.0, first_hidden, None), (5.0, second_hidden, Some("app"))]
                {
                    let mut metric = count(value).with_namespace(namespace);
                    *metric.metadata_mut() = EventMetadata::default().with_origin_metadata(
                        DatadogMetricOriginMetadata::new(Some(10), Some(11), Some(42))
                            .with_metric_type(
                                hidden.then_some(DATADOG_ORIGIN_METRIC_TYPE_NO_INDEX),
                            ),
                    );
                    bucket.push(metric, start());
                }
                let output: Vec<_> = bucket.drain().collect();
                assert_eq!(output.len(), 1);
                assert_wire_count_metadata(
                    &output[0],
                    first_hidden || second_hidden,
                    "",
                    [10, 11, 42],
                );
            }
        }
    }

    #[test]
    fn no_index_promotion_preserves_the_first_effective_origin() {
        for metadata in [
            EventMetadata::default(),
            EventMetadata::default().with_source_type("datadog_agent"),
            EventMetadata::default().with_source_type("statsd"),
            EventMetadata::default().with_source_type("host_metrics"),
            EventMetadata::default().with_origin_metadata(DatadogMetricOriginMetadata::new(
                None,
                Some(31),
                Some(42),
            )),
        ] {
            let mut first = count(3.0);
            *first.metadata_mut() = metadata;
            let origin = wire_origin(&first);
            let mut second = count(5.0);
            *second.metadata_mut() = EventMetadata::default().with_origin_metadata(
                DatadogMetricOriginMetadata::new(Some(90), Some(91), Some(92))
                    .with_metric_type(Some(DATADOG_ORIGIN_METRIC_TYPE_NO_INDEX)),
            );
            let mut bucket = CountBucket::default();
            bucket.push(first, start());
            bucket.push(second, start());
            let output: Vec<_> = bucket.drain().collect();
            assert_eq!(output.len(), 1);
            assert_wire_count_metadata(&output[0], true, "", origin);
        }
    }

    #[test]
    fn first_source_type_name_is_retained_including_when_absent() {
        for (first_name, second_name) in [
            (Some("foo"), Some("bar")),
            (Some("bar"), Some("foo")),
            (None, Some("foo")),
            (Some("foo"), None),
        ] {
            let mut bucket = CountBucket::default();
            for (value, name) in [(3.0, first_name), (5.0, second_name)] {
                let mut metric = count(value);
                if let Some(name) = name {
                    metric.replace_tag("source_type_name".to_owned(), name.to_owned());
                }
                bucket.push(metric, start());
            }
            let output: Vec<_> = bucket.drain().collect();
            assert_eq!(output.len(), 1);
            assert_wire_count_metadata(&output[0], false, first_name.unwrap_or_default(), [0; 3]);
        }
    }

    #[tokio::test]
    async fn no_index_promotion_preserves_all_finalizers() {
        let (batch, mut receiver) = BatchNotifier::new_with_receiver();
        let mut first = count(3.0).with_batch_notifier(&batch);
        first.metadata_mut().set_source_type("statsd");
        let origin = wire_origin(&first);
        let mut second = count(5.0).with_batch_notifier(&batch);
        *second.metadata_mut() = std::mem::take(second.metadata_mut()).with_origin_metadata(
            DatadogMetricOriginMetadata::default()
                .with_metric_type(Some(DATADOG_ORIGIN_METRIC_TYPE_NO_INDEX)),
        );
        drop(batch);
        let mut bucket = CountBucket::default();
        bucket.push(first, start());
        bucket.push(second, start());
        let output: Vec<_> = bucket.drain().collect();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].metadata().finalizers().len(), 2);
        assert_wire_count_metadata(&output[0], true, "", origin);
        assert!((&mut receiver).now_or_never().is_none());
        output[0].metadata().update_status(EventStatus::Delivered);
        drop(output);
        assert_eq!(receiver.await, BatchStatus::Delivered);
    }

    #[test]
    fn explicit_default_api_key_shares_a_count_bucket() {
        for forwarded_first in [false, true] {
            let mut bucket = CountBucket {
                config: CountAggregationConfig {
                    default_api_key: Some(Arc::from("default-key")),
                    ..CountAggregationConfig::default()
                },
                ..CountBucket::default()
            };
            let mut forwarded = count(5.0);
            forwarded
                .metadata_mut()
                .set_datadog_api_key(Arc::from("default-key"));
            let input = if forwarded_first {
                [forwarded, count(3.0)]
            } else {
                [count(3.0), forwarded]
            };
            for metric in input {
                bucket.push(metric, start());
            }
            let output: Vec<_> = bucket.drain().collect();
            assert_eq!(output.len(), 1);
            assert_eq!(output[0].value(), &MetricValue::Counter { value: 8.0 });
            assert_eq!(
                output[0]
                    .metadata()
                    .datadog_api_key()
                    .unwrap_or_else(|| Arc::from("default-key"))
                    .as_ref(),
                "default-key"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn sustained_clock_rollback_holds_counts_until_utc_catches_up() {
        let clock = Arc::new(Mutex::new(start()));
        let current = Arc::clone(&clock);
        let (sender, input) = mpsc::unbounded();
        let mut settings = limits();
        settings.item_limit = 2;
        let mut output = Box::pin(aggregate_counts_with_clock(
            input,
            settings,
            CountAggregationConfig::default(),
            move || *current.lock().unwrap(),
        ));
        sender.unbounded_send(count(2.0)).unwrap();
        assert!(output.next().now_or_never().is_none());
        *clock.lock().unwrap() = start() + TimeDelta::seconds(1);
        advance(Duration::from_secs(1)).await;
        assert_eq!(
            output.next().await,
            Some(count(2.0).with_timestamp(Some(start())))
        );

        *clock.lock().unwrap() = start() - TimeDelta::minutes(15);
        for value in [3.0, 5.0, 7.0] {
            sender.unbounded_send(count(value)).unwrap();
        }
        drop(sender);
        assert!(output.next().now_or_never().is_none());
        for second in 1..=3 {
            *clock.lock().unwrap() = start() - TimeDelta::minutes(15) + TimeDelta::seconds(second);
            advance(Duration::from_secs(1)).await;
            assert!(
                output.next().now_or_never().is_none(),
                "rollback must not emit future COUNTs"
            );
        }

        *clock.lock().unwrap() = start() + TimeDelta::seconds(1);
        advance(Duration::from_secs(1)).await;
        assert!(output.next().now_or_never().is_none());
        *clock.lock().unwrap() = start() + TimeDelta::seconds(2);
        advance(Duration::from_secs(1)).await;
        assert_eq!(
            output.next().await,
            Some(count(8.0).with_timestamp(Some(start() + TimeDelta::seconds(1))))
        );
        assert!(output.next().now_or_never().is_none());
        *clock.lock().unwrap() = start() + TimeDelta::seconds(3);
        advance(Duration::from_secs(1)).await;
        assert_eq!(
            output.next().await,
            Some(count(7.0).with_timestamp(Some(start() + TimeDelta::seconds(2))))
        );
        assert_eq!(output.next().await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn dedicated_count_input_rejects_timestamped_and_non_count_metrics() {
        let inputs = [
            count(3.0).with_timestamp(Some(start() - TimeDelta::seconds(10))),
            count(3.0).with_timestamp(Some(start() + TimeDelta::seconds(10))),
            count(3.0).with_interval_ms(NonZeroU32::new(1)),
            Metric::new(
                "absolute",
                MetricKind::Absolute,
                MetricValue::Counter { value: 3.0 },
            ),
            Metric::new(
                "gauge",
                MetricKind::Absolute,
                MetricValue::Gauge { value: 3.0 },
            ),
        ];
        for metric in inputs {
            let (notifier, receiver) = BatchNotifier::new_with_receiver();
            let input = metric.with_batch_notifier(&notifier);
            drop(notifier);
            let before = Instant::now();
            let output: Vec<_> = aggregate_counts_at(stream::iter([input]), limits(), start())
                .collect()
                .await;
            assert!(
                output.is_empty(),
                "unsupported COUNT inputs must be rejected"
            );
            assert_eq!(receiver.await, BatchStatus::Rejected);
            assert_eq!(Instant::now(), before);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn forward_clock_correction_refreshes_the_next_count_second() {
        let clock = Arc::new(Mutex::new(start()));
        let current = Arc::clone(&clock);
        let (sender, input) = mpsc::unbounded();
        let mut output = Box::pin(aggregate_counts_with_clock(
            input,
            limits(),
            CountAggregationConfig::default(),
            move || *current.lock().unwrap(),
        ));
        sender.unbounded_send(count(2.0)).unwrap();
        assert!(output.next().now_or_never().is_none());
        *clock.lock().unwrap() = start() + TimeDelta::seconds(1);
        advance(Duration::from_secs(1)).await;
        assert_eq!(output.next().await.unwrap().timestamp(), Some(start()));

        *clock.lock().unwrap() = start() + TimeDelta::hours(1) + TimeDelta::milliseconds(750);
        sender.unbounded_send(count(3.0)).unwrap();
        assert!(output.next().now_or_never().is_none());
        advance(Duration::from_millis(249)).await;
        assert!(output.next().now_or_never().is_none());
        *clock.lock().unwrap() = start() + TimeDelta::seconds(3_601);
        advance(Duration::from_millis(1)).await;
        assert_eq!(
            output.next().await.unwrap().timestamp(),
            Some(start() + TimeDelta::hours(1))
        );
        drop(sender);
        assert_eq!(output.next().await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn empty_buckets_do_not_pin_counts_to_a_pre_correction_second() {
        let clock = Arc::new(Mutex::new(start() + TimeDelta::hours(1)));
        let current = Arc::clone(&clock);
        let (sender, input) = mpsc::unbounded();
        let mut output = Box::pin(aggregate_counts_with_clock(
            input,
            limits(),
            CountAggregationConfig::default(),
            move || *current.lock().unwrap(),
        ));
        assert!(output.next().now_or_never().is_none());
        *clock.lock().unwrap() = start();
        advance(Duration::from_secs(5)).await;
        assert!(output.next().now_or_never().is_none());

        sender.unbounded_send(count(3.0)).unwrap();
        assert!(output.next().now_or_never().is_none());
        *clock.lock().unwrap() = start() + TimeDelta::seconds(1);
        advance(Duration::from_secs(1)).await;
        assert_eq!(
            output.next().await,
            Some(count(3.0).with_timestamp(Some(start())))
        );

        *clock.lock().unwrap() = start() + TimeDelta::seconds(1);
        sender.unbounded_send(count(4.0)).unwrap();
        drop(sender);
        assert!(output.next().now_or_never().is_none());
        *clock.lock().unwrap() = start() + TimeDelta::seconds(2);
        advance(Duration::from_secs(1)).await;
        assert_eq!(
            output.next().await,
            Some(count(4.0).with_timestamp(Some(start() + TimeDelta::seconds(1))))
        );
        assert_eq!(output.next().await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn backward_clock_correction_holds_eof_until_utc_closes_the_window() {
        let clock = Arc::new(Mutex::new(start()));
        let current = Arc::clone(&clock);
        let (sender, input) = mpsc::unbounded();
        let mut output = Box::pin(aggregate_counts_with_clock(
            input,
            limits(),
            CountAggregationConfig::default(),
            move || *current.lock().unwrap(),
        ));
        sender.unbounded_send(count(2.0)).unwrap();
        assert!(output.next().now_or_never().is_none());
        *clock.lock().unwrap() = start() + TimeDelta::seconds(1);
        advance(Duration::from_secs(1)).await;
        assert_eq!(output.next().await.unwrap().timestamp(), Some(start()));

        *clock.lock().unwrap() = start() - TimeDelta::seconds(30) + TimeDelta::milliseconds(250);
        sender.unbounded_send(count(3.0)).unwrap();
        drop(sender);
        assert!(output.next().now_or_never().is_none());
        advance(Duration::from_millis(750)).await;
        assert!(output.next().now_or_never().is_none());
        *clock.lock().unwrap() = start() + TimeDelta::seconds(1);
        advance(Duration::from_secs(1)).await;
        assert!(output.next().now_or_never().is_none());
        *clock.lock().unwrap() = start() + TimeDelta::seconds(2);
        advance(Duration::from_secs(1)).await;
        assert_eq!(
            output.next().await,
            Some(count(3.0).with_timestamp(Some(start() + TimeDelta::seconds(1))))
        );
        assert_eq!(output.next().await, None);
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
    async fn timestamped_count_replay_is_rejected_in_later_seconds() {
        let (sender, input) = mpsc::unbounded();
        let mut output = Box::pin(aggregate_counts_at(input, limits(), start()));
        for _ in 0..2 {
            let (notifier, receiver) = BatchNotifier::new_with_receiver();
            sender
                .unbounded_send(
                    count(3.0)
                        .with_timestamp(Some(start() - TimeDelta::seconds(10)))
                        .with_batch_notifier(&notifier),
                )
                .unwrap();
            drop(notifier);
            assert!(output.next().now_or_never().is_none());
            assert_eq!(receiver.await, BatchStatus::Rejected);
            advance(Duration::from_secs(2)).await;
        }
        drop(sender);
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
    async fn rates_and_other_metric_types_are_rejected() {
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
        assert_eq!(output, [] as [Metric; 0]);
        assert_eq!(Instant::now(), before);
    }
}
