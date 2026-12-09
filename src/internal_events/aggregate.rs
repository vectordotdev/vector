use std::fmt;

use metrics::Counter;
use vector_lib::{
    NamedInternalEvent, counter,
    internal_event::{
        ComponentEventsDropped, Count, CounterName, INTENTIONAL, InternalEvent, emit,
    },
    registered_event,
};

registered_event!(
    AggregateEventRecorded => {
        events_recorded: Counter = counter!(CounterName::AggregateEventsRecordedTotal),
    }

    fn emit(&self, data: Count) {
        self.events_recorded.increment(data.0 as u64);
    }
);

impl fmt::Debug for AggregateEventRecordedHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AggregateEventRecordedHandle")
            .finish_non_exhaustive()
    }
}

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct AggregateFlushed;

impl InternalEvent for AggregateFlushed {
    fn emit(self) {
        counter!(CounterName::AggregateFlushesTotal).increment(1);
    }
}

registered_event!(
    AggregateUpdateFailed => {
        updates_failed: Counter = counter!(CounterName::AggregateFailedUpdatesTotal),
    }

    fn emit(&self, data: Count) {
        self.updates_failed.increment(data.0 as u64);
    }
);

impl fmt::Debug for AggregateUpdateFailedHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AggregateUpdateFailedHandle")
            .finish_non_exhaustive()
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
        internal_event::{InternalEventHandle, register},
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
        let metrics = capture_metrics(|| register(AggregateUpdateFailed).emit(Count(1)));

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
