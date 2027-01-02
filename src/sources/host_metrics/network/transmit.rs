use heim::net::IoCounters;
#[cfg(target_os = "linux")]
use heim::net::os::linux::IoCountersExt;
#[cfg(windows)]
use heim::net::os::windows::IoCountersExt;
use vector_lib::{event::MetricTags, internal_event::CounterName};

use crate::sources::host_metrics::MetricsBuffer;

#[allow(
    clippy::cast_precision_loss,
    reason = "Preserve the existing conversion of source counters to floating-point metrics. https://github.com/vectordotdev/vector/issues/23659"
)]
pub(super) fn record_transmit_counters(
    output: &mut MetricsBuffer,
    counter: &IoCounters,
    tags: &MetricTags,
) {
    output.counter(
        CounterName::NetworkTransmitPacketsDropTotal,
        counter.drop_sent() as f64,
        tags.clone(),
    );
    output.counter(
        CounterName::NetworkTransmitPacketsTotal,
        counter.packets_sent() as f64,
        tags.clone(),
    );
}
