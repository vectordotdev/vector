use std::{collections::HashMap, sync::Arc, time::Duration};

use vector_lib::{
    event::{
        EventFinalizer, EventFinalizers, EventMetadata, Metric, MetricKind, MetricTags,
        MetricValue, metric::Bucket,
    },
    opentelemetry::metrics::exponential::{self, DurationHistogram},
};

use super::{ServiceGraphConfig, delivery};

/// Dimensions are in config order, always client then server. Build the
/// output tag map once per series per flush instead of once per request.
#[derive(Eq, Hash, PartialEq)]
pub(super) struct Labels {
    pub(super) client: String,
    pub(super) server: String,
    pub(super) connection: &'static str,
    pub(super) failed: Option<bool>,
    pub(super) virtual_side: Option<&'static str>,
    pub(super) dimensions: Vec<(Arc<str>, String)>,
}

impl Labels {
    fn into_tags(self) -> MetricTags {
        let mut tags = MetricTags::from([
            ("client".into(), self.client),
            ("server".into(), self.server),
            ("connection_type".into(), self.connection.into()),
        ]);
        if let Some(failed) = self.failed {
            tags.insert("failed".into(), failed.to_string());
        }
        if let Some(side) = self.virtual_side {
            tags.insert("virtual_node".into(), side);
        }
        tags.extend(
            self.dimensions
                .into_iter()
                .map(|(key, value)| (key.to_string(), value)),
        );
        tags
    }
}

/// Vector sinks merge increments by their explicit boundaries. Always keep
/// those stable, even when OTLP also needs an adaptive representation.
#[derive(Default)]
struct Histogram {
    buckets: Vec<Bucket>,
    sum: f64,
    exponential: Option<Box<DurationHistogram>>,
}

impl Histogram {
    fn observe(&mut self, duration: Duration, config: &ServiceGraphConfig) {
        if self.buckets.is_empty() {
            self.buckets = config
                .latency_histogram_buckets
                .iter()
                .copied()
                .chain([f64::INFINITY])
                .map(|upper_limit| Bucket {
                    upper_limit,
                    count: 0,
                })
                .collect();
            if config.exponential_histogram_max_size != 0 {
                self.exponential = Some(Box::new(DurationHistogram::new(
                    config.exponential_histogram_max_size,
                )));
            }
        }
        let value = duration.as_secs_f64();
        // Datadog constructs sketches from disjoint counts including overflow.
        let i = self.buckets.partition_point(|b| b.upper_limit < value);
        self.buckets[i].count += 1;
        self.sum += value;
        if let Some(histogram) = &mut self.exponential {
            histogram.observe(duration);
        }
    }

    fn value(self, count: u64, metadata: &mut EventMetadata) -> MetricValue {
        if let Some(histogram) = self.exponential {
            histogram.attach(metadata, &self.buckets, self.sum);
        } else {
            exponential::mark_seconds(metadata);
        }
        MetricValue::AggregatedHistogram {
            buckets: self.buckets,
            count,
            sum: Some(self.sum),
        }
    }
}

// Even a single hot series can retain many input acknowledgements during
// a long flush interval. Limit input references across series. Each messaging
// series has one additional delivery observer, bounded by max_series.
pub(super) const MAX_FINALIZERS: usize = 8192;

#[derive(Default)]
struct Series {
    requests: u64,
    client: Histogram,
    server: Histogram,
    dropped: u64,
    unpaired: u64,
    finalizers: EventFinalizers,
    // Pairs in a series are sent together, so they can share one outcome.
    delivery: Option<(delivery::Receipt, EventFinalizer)>,
}

#[derive(Default)]
pub(super) struct Metrics {
    series: HashMap<Labels, Series>,
    finalizer_count: usize,
    pub(super) ready: Vec<Metric>,
}

impl Metrics {
    fn series(
        &mut self,
        config: &ServiceGraphConfig,
        tags: Labels,
        finalizers: EventFinalizers,
    ) -> &mut Series {
        if self.finalizer_count.saturating_add(finalizers.len()) > MAX_FINALIZERS
            || (self.series.len() >= config.max_series && !self.series.contains_key(&tags))
        {
            self.flush();
        }
        let series = self.series.entry(tags).or_default();
        if series.finalizers != finalizers {
            self.finalizer_count += finalizers.len();
            series.finalizers.merge(finalizers);
        }
        series
    }

    pub(super) fn observe(
        &mut self,
        config: &ServiceGraphConfig,
        tags: Labels,
        client: Duration,
        server: Duration,
        finalizers: EventFinalizers,
    ) -> Option<delivery::Receipt> {
        let messaging = tags.connection == "messaging_system";
        let series = self.series(config, tags, finalizers);
        series.requests += 1;
        series.client.observe(client, config);
        series.server.observe(server, config);
        // A source can enable acknowledgements while a producer is still
        // cached. Keep the outcome even when the first input had no notifier.
        messaging.then(|| {
            let (receipt, _) = series.delivery.get_or_insert_with(delivery::receipt);
            receipt.clone()
        })
    }

    pub(super) fn unmatched(
        &mut self,
        config: &ServiceGraphConfig,
        tags: Labels,
        dropped: bool,
        finalizers: EventFinalizers,
    ) {
        let series = self.series(config, tags, finalizers);
        if dropped {
            series.dropped += 1;
        } else {
            series.unpaired += 1;
        }
    }

    #[allow(
        clippy::cast_precision_loss,
        reason = "Vector counters store f64 values"
    )]
    pub(super) fn flush(&mut self) {
        if self.series.is_empty() {
            return;
        }
        // OTLP requires a collection time. A flush can also be triggered by
        // capacity or shutdown, so use the actual time for the entire batch.
        self.finalizer_count = 0;
        let timestamp = chrono::Utc::now();
        for (labels, mut series) in self.series.drain() {
            // Delay attaching the observer so identical input finalizers
            // still compare equal during fan-out.
            if let Some((_, observer)) = series.delivery {
                series.finalizers.add(observer);
            }
            let failed = labels.failed == Some(true);
            let tags = labels.into_tags();
            let metadata = EventMetadata::default().with_finalizers(series.finalizers);
            let mut emit = |name, value, metadata| {
                self.ready.push(
                    Metric::new_with_metadata(name, MetricKind::Incremental, value, metadata)
                        .with_timestamp(Some(timestamp))
                        .with_tags(Some(tags.clone())),
                );
            };
            for (name, count) in [
                ("traces_service_graph_unpaired_spans_total", series.unpaired),
                ("traces_service_graph_dropped_spans_total", series.dropped),
                ("traces_service_graph_request_total", series.requests),
            ] {
                if count > 0 {
                    emit(
                        name,
                        MetricValue::Counter {
                            value: count as f64,
                        },
                        metadata.clone(),
                    );
                }
            }
            if series.requests > 0 {
                if failed {
                    emit(
                        "traces_service_graph_request_failed_total",
                        MetricValue::Counter {
                            value: series.requests as f64,
                        },
                        metadata.clone(),
                    );
                }
                for (name, histogram) in [
                    ("traces_service_graph_request_client", series.client),
                    ("traces_service_graph_request_server", series.server),
                ] {
                    let mut latency_metadata = metadata.clone();
                    let value = histogram.value(series.requests, &mut latency_metadata);
                    emit(name, value, latency_metadata);
                }
            }
        }
    }
}
