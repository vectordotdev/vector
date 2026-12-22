use heim::{
    memory::{Memory, os::macos::MemoryExt},
    units::information::byte,
};
use vector_lib::{event::MetricTags, internal_event::GaugeName};

use crate::sources::host_metrics::MetricsBuffer;

#[allow(
    clippy::cast_precision_loss,
    reason = "Preserve the existing conversion of source counters to floating-point metrics. https://github.com/vectordotdev/vector/issues/23659"
)]
pub(super) fn record_memory(output: &mut MetricsBuffer, memory: &Memory) {
    output.gauge(
        GaugeName::MemoryActiveBytes,
        memory.active().get::<byte>() as f64,
        MetricTags::default(),
    );
    output.gauge(
        GaugeName::MemoryInactiveBytes,
        memory.inactive().get::<byte>() as f64,
        MetricTags::default(),
    );
    output.gauge(
        GaugeName::MemoryWiredBytes,
        memory.wire().get::<byte>() as f64,
        MetricTags::default(),
    );
}
