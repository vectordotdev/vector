//! Correlate OpenTelemetry spans into service graph metrics.

use std::{collections::HashMap, pin::Pin, time::Duration};

use async_stream::stream;
use futures::{Stream, StreamExt as _};
use tokio::time::{Instant, MissedTickBehavior, interval_at};
use vector_lib::{
    configurable::configurable_component,
    event::{
        Event,
        typed_trace::{TraceConversionIssue, TraceConversionReporter},
    },
    internal_event::emit,
    opentelemetry::{metrics::exponential::SIZE_RANGE, typed_trace::legacy_to_typed},
};

use crate::{
    config::{DataType, Input, OutputId, TransformConfig, TransformContext, TransformOutput},
    internal_events::ServiceGraphConversionError,
    schema,
    transforms::{TaskTransform, Transform},
};

mod delivery;
mod graph;
mod metrics;
#[cfg(test)]
mod tests;

use graph::Graph;

/// Configuration for the `service_graph` transform.
///
/// Send all spans of a trace to the same instance. This consumes OpenTelemetry
/// traces, in either flattened or preserved OTLP layout, and emits incremental
/// metrics. Route a separate copy to a trace sink if traces are also needed.
#[configurable_component(transform(
    "service_graph",
    "Build service dependency metrics from OpenTelemetry traces."
))]
#[derive(Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct ServiceGraphConfig {
    /// Limit and retention period for spans waiting for a peer.
    pub store: StoreConfig,
    /// Explicit upper bounds for latency histograms, in seconds.
    pub latency_histogram_buckets: Vec<f64>,
    /// Maximum number of positive buckets in an adaptive base-2 latency histogram.
    /// Zero uses the explicit bounds. Values from 2 to 16384 enable exponential
    /// histograms for OTLP output. Other sinks always receive the stable
    /// explicit bounds. Memory use grows with bucket count and active series.
    pub exponential_histogram_max_size: usize,
    /// Additional scalar attributes to include as client and server tags.
    /// Resource attributes take precedence over span attributes. Attribute names
    /// are preserved, so `http.method` produces `client_http.method` on clients.
    /// Use low-cardinality attributes to limit the number of metric series.
    pub dimensions: Vec<String>,
    /// Ordered attributes identifying a database on a client span.
    pub database_name_attributes: Vec<String>,
    /// Ordered span attributes for missing peers. An empty list disables virtual nodes.
    pub virtual_node_peer_attributes: Vec<String>,
    /// Label which side of the edge is virtual.
    pub virtual_node_extra_label: bool,
    /// How often to expire unmatched spans, in milliseconds.
    pub store_expiration_loop_ms: u64,
    /// Interval between metric flushes, in milliseconds. Zero flushes after each input event.
    pub metrics_flush_interval_ms: u64,
    /// Flush early when this many distinct label sets are buffered.
    pub max_series: usize,
}

/// Limits for the in-memory span store.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct StoreConfig {
    /// Maximum number of pending endpoints. A consumer uses a slot per
    /// distinct link with room for a fallback parent in the first slot.
    /// A full store still accepts matches.
    pub max_items: usize,
    /// Maximum wait for a matching span in milliseconds, measured from arrival.
    pub ttl_ms: u64,
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self {
            max_items: 1000,
            ttl_ms: 2000,
        }
    }
}

impl Default for ServiceGraphConfig {
    fn default() -> Self {
        Self {
            store: StoreConfig::default(),
            latency_histogram_buckets: vec![
                0.002, 0.004, 0.006, 0.008, 0.01, 0.05, 0.1, 0.2, 0.4, 0.8, 1.0, 1.4, 2.0, 5.0,
                10.0, 15.0,
            ],
            exponential_histogram_max_size: 0,
            dimensions: Vec::new(),
            database_name_attributes: vec!["db.name".into()],
            virtual_node_peer_attributes: vec![
                "peer.service".into(),
                "db.name".into(),
                "db.system".into(),
            ],
            virtual_node_extra_label: false,
            store_expiration_loop_ms: 2000,
            metrics_flush_interval_ms: 15_000,
            max_series: 10_000,
        }
    }
}

impl ServiceGraphConfig {
    fn validate(&self) -> crate::Result<()> {
        if self.store.max_items == 0
            || self.store.ttl_ms == 0
            || self.store_expiration_loop_ms == 0
            || self.max_series == 0
        {
            return Err("store.max_items, store.ttl_ms, store_expiration_loop_ms and max_series must be positive".into());
        }
        for interval in [
            self.store_expiration_loop_ms,
            self.metrics_flush_interval_ms,
        ] {
            if Instant::now()
                .checked_add(Duration::from_millis(interval))
                .is_none()
            {
                return Err("service graph timer interval is too large".into());
            }
        }
        if self.exponential_histogram_max_size != 0 {
            if !SIZE_RANGE.contains(&self.exponential_histogram_max_size) {
                return Err(
                    "exponential_histogram_max_size must be zero or between 2 and 16384".into(),
                );
            }
            if self.latency_histogram_buckets != Self::default().latency_histogram_buckets {
                return Err(
                    "custom latency_histogram_buckets cannot be combined with exponential_histogram_max_size".into(),
                );
            }
        }
        let bounds = &self.latency_histogram_buckets;
        if bounds.is_empty()
            || bounds.iter().any(|b| !b.is_finite() || *b <= 0.0)
            || bounds.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err("latency_histogram_buckets must contain strictly increasing positive finite seconds".into());
        }
        let mut labels = std::collections::HashSet::new();
        for dimension in &self.dimensions {
            if dimension.is_empty() || !labels.insert(dimension) {
                return Err("dimensions must produce distinct nonempty tag names".into());
            }
        }
        Ok(())
    }
}

impl_generate_config_from_default!(ServiceGraphConfig);

#[async_trait::async_trait]
#[typetag::serde(name = "service_graph")]
impl TransformConfig for ServiceGraphConfig {
    async fn build(&self, _: &TransformContext) -> crate::Result<Transform> {
        self.validate()?;
        Ok(Transform::event_task(Graph::new(self.clone())))
    }

    fn input(&self) -> Input {
        Input::trace()
    }

    fn outputs(
        &self,
        _: &TransformContext,
        _: &[(OutputId, schema::Definition)],
    ) -> Vec<TransformOutput> {
        vec![TransformOutput::new(DataType::Metric, HashMap::new())]
    }
}

struct ConversionReporter;

impl TraceConversionReporter for ConversionReporter {
    fn report(&mut self, issue: TraceConversionIssue<'_>) {
        // Normalization and partial losses (e.g. one bad link) do not
        // discard the span. An empty grouping may follow rejected spans.
        match issue {
            TraceConversionIssue::RejectedSpan { .. } => emit(ServiceGraphConversionError {
                error_code: "invalid_identifier",
                reason: "Dropped a service graph span with an invalid identifier.",
            }),
            TraceConversionIssue::MalformedGrouping => emit(ServiceGraphConversionError {
                error_code: "malformed_grouping",
                reason: "Dropped a malformed OTLP resource or scope group.",
            }),
            _ => {}
        }
    }
}

fn timer(ms: u64) -> tokio::time::Interval {
    let period = Duration::from_millis(ms);
    let mut timer = interval_at(Instant::now() + period, period);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    timer
}

impl TaskTransform<Event> for Graph {
    fn transform(
        mut self: Box<Self>,
        mut input: Pin<Box<dyn Stream<Item = Event> + Send>>,
    ) -> Pin<Box<dyn Stream<Item = Event> + Send>> {
        Box::pin(stream! {
            let mut expiry = timer(self.config.store_expiration_loop_ms);
            let immediate = self.config.metrics_flush_interval_ms == 0;
            let mut flush = timer(self.config.metrics_flush_interval_ms.max(1));
            loop {
                let (event, flush_due) = tokio::select! {
                    _ = expiry.tick() => (None, false),
                    _ = flush.tick(), if !immediate => (None, true),
                    event = input.next() => match event {
                        None => break,
                        Some(Event::Trace(trace)) => (Some(trace), false),
                        Some(_) => continue,
                    }
                };
                // Expire first even when both timers become ready together.
                let now = Instant::now();
                while self.expire_one(Some(now)) {
                    for metric in self.metrics.ready.drain(..) {
                        yield Event::Metric(metric);
                    }
                }
                if let Some(event) = event {
                    self.begin_input();
                    let finalizers = event.metadata().finalizers().clone();
                    match legacy_to_typed(event, &mut ConversionReporter) {
                        Ok(traces) => {
                            for trace in traces {
                                if trace.resource().service.as_deref().is_none_or(str::is_empty) {
                                    emit(ServiceGraphConversionError {
                                        error_code: "missing_service_name",
                                        reason: "Dropped a trace without a nonempty service.name.",
                                    });
                                    continue;
                                }
                                for span in trace.spans() {
                                    for pair in self.record_span(&trace, span, now) {
                                        self.record_pair(pair);
                                        for metric in self.metrics.ready.drain(..) {
                                            yield Event::Metric(metric);
                                        }
                                    }
                                    // Apply downstream backpressure inside preserved batches.
                                    for metric in self.metrics.ready.drain(..) {
                                        yield Event::Metric(metric);
                                    }
                                }
                            }
                            self.finish_input(&finalizers);
                        }
                        Err(_) => emit(ServiceGraphConversionError {
                            error_code: "invalid_trace_layout",
                            reason: "Expected an OpenTelemetry trace in flattened or preserved layout.",
                        }),
                    }
                }
                if immediate || flush_due { self.metrics.flush(); }
                for metric in self.metrics.ready.drain(..) {
                    yield Event::Metric(metric);
                }
            }
            while self.expire_one(None) {
                for metric in self.metrics.ready.drain(..) {
                    yield Event::Metric(metric);
                }
            }
            self.metrics.flush();
            for metric in self.metrics.ready.drain(..) {
                yield Event::Metric(metric);
            }
        })
    }
}
