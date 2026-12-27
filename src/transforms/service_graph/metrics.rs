use std::{collections::HashMap, sync::Arc};

use vector_lib::event::{
    EventFinalizers, EventMetadata, Metric, MetricKind, MetricTags, MetricValue, metric::Bucket,
};

use super::ServiceGraphConfig;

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

#[derive(Default)]
struct Histogram {
    buckets: Vec<Bucket>,
    sum: f64,
}

impl Histogram {
    fn observe(&mut self, value: f64, bounds: &[f64]) {
        if self.buckets.is_empty() {
            self.buckets = bounds
                .iter()
                .map(|&upper_limit| Bucket {
                    upper_limit,
                    count: 0,
                })
                .collect();
        }
        // Vector stores disjoint buckets, with overflow implicit in the total.
        let i = self.buckets.partition_point(|b| b.upper_limit < value);
        if let Some(bucket) = self.buckets.get_mut(i) {
            bucket.count += 1;
        }
        self.sum += value;
    }

    fn value(self, count: u64) -> MetricValue {
        MetricValue::AggregatedHistogram {
            buckets: self.buckets,
            count,
            sum: Some(self.sum),
        }
    }
}

#[derive(Default)]
struct Series {
    requests: u64,
    client: Histogram,
    server: Histogram,
    dropped: u64,
    unpaired: u64,
    finalizers: EventFinalizers,
}

#[derive(Default)]
pub(super) struct Metrics {
    series: HashMap<Labels, Series>,
    pub(super) ready: Vec<Metric>,
}

impl Metrics {
    fn series(
        &mut self,
        config: &ServiceGraphConfig,
        tags: Labels,
        finalizers: EventFinalizers,
    ) -> &mut Series {
        if self.series.len() >= config.max_series && !self.series.contains_key(&tags) {
            self.flush();
        }
        let series = self.series.entry(tags).or_default();
        series.finalizers.merge(finalizers);
        series
    }

    pub(super) fn observe(
        &mut self,
        config: &ServiceGraphConfig,
        tags: Labels,
        client: f64,
        server: f64,
        finalizers: EventFinalizers,
    ) {
        let series = self.series(config, tags, finalizers);
        series.requests += 1;
        series
            .client
            .observe(client, &config.latency_histogram_buckets);
        series
            .server
            .observe(server, &config.latency_histogram_buckets);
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
        for (labels, series) in self.series.drain() {
            let failed = labels.failed == Some(true);
            let tags = labels.into_tags();
            let metadata = EventMetadata::default().with_finalizers(series.finalizers);
            let mut emit = |name, value| {
                self.ready.push(
                    Metric::new_with_metadata(
                        name,
                        MetricKind::Incremental,
                        value,
                        metadata.clone(),
                    )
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
                    );
                }
                emit(
                    "traces_service_graph_request_client",
                    series.client.value(series.requests),
                );
                emit(
                    "traces_service_graph_request_server",
                    series.server.value(series.requests),
                );
            }
        }
    }
}
