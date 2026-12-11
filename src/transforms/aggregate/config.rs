use std::collections::HashMap;

use vector_lib::{configurable::configurable_component, event::MetricValue};

use super::Aggregate;
use crate::{
    config::{DataType, Input, OutputId, TransformConfig, TransformContext, TransformOutput},
    schema,
    transforms::Transform,
};

/// Configuration for the `aggregate` transform.
#[configurable_component(transform("aggregate", "Aggregate metrics passing through a topology."))]
#[derive(Clone, Debug, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AggregateConfig {
    /// The interval between flushes, in milliseconds.
    ///
    /// Must be greater than zero. During this time frame, metrics with the same series data
    /// (name, namespace, tags, and so on) are aggregated.
    #[serde(default = "default_interval_ms")]
    #[configurable(metadata(docs::human_name = "Flush Interval"))]
    pub interval_ms: u64,
    /// Function to use for aggregation.
    ///
    /// Some of the functions may only function on incremental and some only on absolute metrics.
    #[serde(default = "default_mode")]
    pub mode: AggregationMode,

    /// Event-time aggregation settings.
    ///
    /// When present, metrics are grouped into buckets based on their timestamps rather than when
    /// they are processed. Omit this block to keep the default system-time behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_time: Option<EventTimeConfig>,

    /// Set `interval_ms` on each aggregated incremental metric to the flush interval.
    ///
    /// Downstream components can then treat an aggregated counter as a rate over the flush
    /// interval. For example, the `datadog_metrics` sink sends counters that have an interval
    /// as rates. Absolute metrics and metrics that pass through unchanged are not modified.
    ///
    /// In system-time mode, aggregated metrics also get the start of their flush window as their
    /// timestamp, so that a sink cannot combine two windows into one point. With `event_time`,
    /// they keep their bucket timestamps.
    ///
    /// When enabled, `interval_ms` must be a whole number of seconds (a multiple of 1000) and
    /// must not be greater than 4294967295 (about 49.7 days).
    #[serde(default)]
    pub set_interval_ms: bool,
}

/// Settings for event-time aggregation windows.
#[configurable_component]
#[derive(Clone, Debug, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EventTimeConfig {
    /// Grace period for late-arriving events, in milliseconds.
    ///
    /// Each bucket accepts events until the system clock reaches
    /// `bucket_end + allowed_lateness_ms`, where `bucket_end` is the exclusive end of the
    /// event-time window. That cutoff is enforced when events are recorded, not only when a
    /// periodic flush runs. Once a bucket is emitted it is closed permanently; any later
    /// events whose timestamp falls inside it are handled according to `late_events`.
    ///
    /// Set to 0 for strict ordering (no late events allowed).
    #[serde(default)]
    #[configurable(metadata(docs::examples = 0, docs::examples = 5000, docs::examples = 30000))]
    pub allowed_lateness_ms: u64,

    /// How to handle events that arrive after their bucket's cutoff.
    ///
    /// - `drop` (default) discards the event and increments `component_discarded_events_total`
    /// - `forward` skips aggregation and forwards the event downstream unchanged, optionally
    ///   restricted to `metric_types`
    ///
    /// Forwarded events keep their original timestamp, so they can share a timestamp with the
    /// aggregate emitted for their bucket. Sinks that overwrite values for an identical timestamp,
    /// such as the Datadog Metrics sink, may then replace the aggregate with the late value.
    /// Sinks that convert absolute metrics to deltas, such as the Datadog Metrics sink, treat a
    /// late absolute counter or histogram as a reset and reset their baseline, inflating the
    /// next delta. Forwarded events also carry their raw value, not a count or delta, in `count`
    /// and `diff` modes.
    #[serde(default)]
    pub late_events: LateEvents,

    /// How to handle events with missing timestamps.
    ///
    /// Metrics that pass through unchanged for the configured mode do not require a timestamp.
    /// For metrics that would be bucketed:
    /// - `drop` (default) discards the event and increments `component_discarded_events_total`
    /// - `use_system_time` synthesizes a timestamp from the current system clock
    #[serde(default)]
    pub missing_timestamp: MissingTimestamp,

    /// Maximum allowed time drift for future events, in milliseconds.
    ///
    /// Acts as a clock-skew guard: events whose timestamp is further in the future than this
    /// many milliseconds (relative to the current system time) are dropped and counted via
    /// `component_discarded_events_total`. Defaults to 10 seconds.
    ///
    /// Set to 0 to allow events at any future time.
    #[serde(default = "default_max_future_ms")]
    #[configurable(metadata(
        docs::examples = 0,
        docs::examples = 60000,
        docs::examples = 300_000
    ))]
    pub max_future_ms: u64,
}

impl Default for EventTimeConfig {
    fn default() -> Self {
        Self {
            allowed_lateness_ms: 0,
            late_events: LateEvents::default(),
            missing_timestamp: MissingTimestamp::Drop,
            max_future_ms: default_max_future_ms(),
        }
    }
}

/// Behavior for metrics that are missing a timestamp in event-time mode.
#[configurable_component]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[configurable(description = "How to handle metrics that are missing a timestamp.")]
#[serde(rename_all = "snake_case")]
pub enum MissingTimestamp {
    /// Drop the event and count it via `component_discarded_events_total`.
    #[default]
    Drop,

    /// Use the current system time as the event timestamp.
    UseSystemTime,
}

/// Settings for metrics that arrive after their bucket's cutoff in event-time mode.
#[configurable_component]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LateEvents {
    /// The late event handling strategy to use.
    #[serde(default)]
    pub strategy: LateEventsStrategy,

    /// Metric types that may be forwarded.
    ///
    /// When set, a late event is forwarded only if its type is listed and it is incremental; all
    /// other late events are dropped and counted via `component_discarded_events_total`.
    /// Requiring incremental events keeps late absolute counters and histograms from resetting
    /// the baseline of sinks that convert absolute metrics to deltas. The rule applies to every
    /// type, so absolute gauges are dropped too; gauges are usually absolute, so listing `gauge`
    /// rarely forwards anything. When unset, every late event is forwarded.
    ///
    /// Only valid when `strategy` is `forward`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[configurable(metadata(docs::examples = "distribution", docs::examples = "sketch"))]
    pub metric_types: Option<Vec<MetricType>>,
}

/// Strategy for metrics that arrive after their bucket's cutoff in event-time mode.
#[configurable_component]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[configurable(description = "The late event handling strategy to use.")]
#[serde(rename_all = "snake_case")]
pub enum LateEventsStrategy {
    /// Drop the event and count it via `component_discarded_events_total`.
    #[default]
    Drop,

    /// Skip aggregation and forward the event downstream unchanged.
    Forward,
}

/// A metric value type, used to select which late events are forwarded.
#[configurable_component]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[configurable(description = "A metric value type.")]
#[serde(rename_all = "snake_case")]
pub enum MetricType {
    /// A `counter` metric.
    Counter,

    /// A `gauge` metric.
    Gauge,

    /// A `set` metric.
    Set,

    /// A `distribution` metric.
    Distribution,

    /// An `aggregated_histogram` metric.
    AggregatedHistogram,

    /// An `aggregated_summary` metric.
    AggregatedSummary,

    /// A `sketch` metric.
    Sketch,
}

impl MetricType {
    /// Returns the type of the given metric value.
    pub(crate) const fn of(value: &MetricValue) -> Self {
        match value {
            MetricValue::Counter { .. } => Self::Counter,
            MetricValue::Gauge { .. } => Self::Gauge,
            MetricValue::Set { .. } => Self::Set,
            MetricValue::Distribution { .. } => Self::Distribution,
            MetricValue::AggregatedHistogram { .. } => Self::AggregatedHistogram,
            MetricValue::AggregatedSummary { .. } => Self::AggregatedSummary,
            MetricValue::Sketch { .. } => Self::Sketch,
        }
    }
}

pub(crate) const fn default_max_future_ms() -> u64 {
    10000 // 10 seconds default
}

#[configurable_component]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[configurable(description = "The aggregation mode to use.")]
pub enum AggregationMode {
    /// Default mode. Sums incremental metrics and uses the latest value for absolute metrics.
    #[default]
    Auto,

    /// Sums incremental metrics; absolute metrics pass through unchanged.
    Sum,

    /// Returns the latest value for absolute metrics; incremental metrics pass through unchanged.
    Latest,

    /// Counts metrics for incremental and absolute metrics
    Count,

    /// Returns difference between latest value for absolute; incremental metrics pass through unchanged.
    Diff,

    /// Max value of absolute metric; incremental metrics pass through unchanged.
    Max,

    /// Min value of absolute metric; incremental metrics pass through unchanged.
    Min,

    /// Mean value of absolute metric; incremental metrics pass through unchanged.
    Mean,

    /// Stdev value of absolute metric; incremental metrics pass through unchanged.
    Stdev,
}

const fn default_mode() -> AggregationMode {
    AggregationMode::Auto
}

const fn default_interval_ms() -> u64 {
    10 * 1000
}

impl Default for AggregateConfig {
    fn default() -> Self {
        Self {
            interval_ms: default_interval_ms(),
            mode: default_mode(),
            event_time: None,
            set_interval_ms: false,
        }
    }
}

impl AggregateConfig {
    /// Returns `true` when event-time aggregation is enabled.
    #[must_use]
    pub const fn is_event_time(&self) -> bool {
        self.event_time.is_some()
    }
}

impl_generate_config_from_default!(AggregateConfig);

#[async_trait::async_trait]
#[typetag::serde(name = "aggregate")]
impl TransformConfig for AggregateConfig {
    async fn build(&self, _context: &TransformContext) -> crate::Result<Transform> {
        Aggregate::new(self).map(Transform::event_task)
    }

    fn input(&self) -> Input {
        Input::metric()
    }

    fn outputs(
        &self,
        _: &TransformContext,
        _: &[(OutputId, schema::Definition)],
    ) -> Vec<TransformOutput> {
        vec![TransformOutput::new(DataType::Metric, HashMap::new())]
    }
}
