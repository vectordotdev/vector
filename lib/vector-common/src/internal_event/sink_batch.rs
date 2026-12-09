use metrics::{Counter, Histogram};

use super::{CounterName, HistogramName};
use crate::{counter, histogram};

crate::registered_event!(
    BatchSent => {
        events: Histogram = histogram!(HistogramName::ComponentSentBatchEvents),
    }

    fn emit(&self, count: usize) {
        #[allow(clippy::cast_precision_loss)]
        self.events.record(count as f64);
    }
);

/// Why a sink batcher released a batch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BatchFlushReason {
    /// The batch reached its event or byte limit.
    Size,
    /// The batch timeout elapsed.
    Timeout,
    /// The input stream ended, for example on shutdown or reload.
    Shutdown,
}

crate::registered_event!(
    BatchFlushed => {
        size: Counter = counter!(CounterName::ComponentBatchFlushesTotal, "reason" => "size"),
        timeout: Counter = counter!(CounterName::ComponentBatchFlushesTotal, "reason" => "timeout"),
        shutdown: Counter = counter!(CounterName::ComponentBatchFlushesTotal, "reason" => "shutdown"),
    }

    fn emit(&self, reason: BatchFlushReason) {
        match reason {
            BatchFlushReason::Size => &self.size,
            BatchFlushReason::Timeout => &self.timeout,
            BatchFlushReason::Shutdown => &self.shutdown,
        }
        .increment(1);
    }
);
