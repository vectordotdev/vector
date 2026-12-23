use metrics::Counter;
use vector_lib::{
    NamedInternalEvent, counter,
    internal_event::{ComponentEventsDropped, CounterName, INTENTIONAL, InternalEvent, emit},
};

pub(crate) struct AggregateEventRecorded(Counter);

impl AggregateEventRecorded {
    pub(crate) fn new() -> Self {
        Self(counter!(CounterName::AggregateEventsRecordedTotal))
    }

    pub(crate) fn emit(&self) {
        self.0.increment(1);
    }
}

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct AggregateFlushed;

impl InternalEvent for AggregateFlushed {
    fn emit(self) {
        counter!(CounterName::AggregateFlushesTotal).increment(1);
    }
}

pub(crate) struct AggregateUpdateFailed(Counter);

impl AggregateUpdateFailed {
    pub(crate) fn new() -> Self {
        Self(counter!(CounterName::AggregateFailedUpdatesTotal))
    }

    pub(crate) fn emit(&self) {
        self.0.increment(1);
    }
}

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct AggregateEventDropped {
    pub reason: &'static str,
}

impl InternalEvent for AggregateEventDropped {
    fn emit(self) {
        emit(ComponentEventsDropped::<INTENTIONAL> {
            count: 1,
            reason: self.reason,
        });
    }
}

#[cfg(test)]
mod tests {
    use vector_lib::{
        event::{Metric, MetricValue},
        metrics::Controller,
    };

    use super::*;

    fn capture_metrics(emit: impl FnOnce()) -> Vec<Metric> {
        vector_lib::metrics::init_test();
        let controller = Controller::get().unwrap();
        controller.reset();

        emit();

        controller.capture_metrics()
    }

    fn assert_single_metric<'a>(metrics: &'a [Metric], name: &str) -> &'a Metric {
        let matches = metrics
            .iter()
            .filter(|metric| metric.name() == name)
            .collect::<Vec<_>>();
        assert_eq!(matches.len(), 1, "expected exactly one metric named {name}");
        matches[0]
    }

    #[test]
    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(clippy::float_cmp, reason = "Counters are exact integers")]
    fn emits_only_aggregate_failed_updates_total() {
        let metrics = capture_metrics(|| AggregateUpdateFailed::new().emit());

        let total = assert_single_metric(&metrics, "aggregate_failed_updates_total");
        assert!(
            matches!(total.value(), MetricValue::Counter { value } if *value == 1.0),
            "expected counter with value 1",
        );
        assert!(
            metrics
                .iter()
                .all(|metric| metric.name() != "aggregate_failed_updates"),
            "legacy counter must not be emitted",
        );
    }
}
