use heim::units::information::byte;
use vector_lib::{event::MetricTags, internal_event::GaugeName, internal_event::emit};

use super::HostMetrics;
use crate::internal_events::HostMetricsScrapeDetailError;

#[cfg(target_os = "linux")]
#[path = "memory/linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "memory/macos.rs"]
mod platform;
#[cfg(unix)]
use super::unix;

impl HostMetrics {
    #[allow(
        clippy::cast_precision_loss,
        reason = "Preserve the existing conversion of source counters to floating-point metrics. https://github.com/vectordotdev/vector/issues/23659"
    )]
    pub async fn memory_metrics(&self, output: &mut super::MetricsBuffer) {
        output.name = "memory";
        match heim::memory::memory().await {
            Ok(memory) => {
                output.gauge(
                    GaugeName::MemoryTotalBytes,
                    memory.total().get::<byte>() as f64,
                    MetricTags::default(),
                );
                output.gauge(
                    GaugeName::MemoryFreeBytes,
                    memory.free().get::<byte>() as f64,
                    MetricTags::default(),
                );
                output.gauge(
                    GaugeName::MemoryAvailableBytes,
                    memory.available().get::<byte>() as f64,
                    MetricTags::default(),
                );
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                platform::record_memory(output, &memory);
            }
            Err(error) => {
                emit(HostMetricsScrapeDetailError {
                    message: "Failed to load memory info.",
                    error,
                });
            }
        }
    }

    #[allow(
        clippy::cast_precision_loss,
        reason = "Preserve the existing conversion of source counters to floating-point metrics. https://github.com/vectordotdev/vector/issues/23659"
    )]
    pub async fn swap_metrics(&self, output: &mut super::MetricsBuffer) {
        output.name = "memory";
        match heim::memory::swap().await {
            Ok(swap) => {
                output.gauge(
                    GaugeName::MemorySwapFreeBytes,
                    swap.free().get::<byte>() as f64,
                    MetricTags::default(),
                );
                output.gauge(
                    GaugeName::MemorySwapTotalBytes,
                    swap.total().get::<byte>() as f64,
                    MetricTags::default(),
                );
                output.gauge(
                    GaugeName::MemorySwapUsedBytes,
                    swap.used().get::<byte>() as f64,
                    MetricTags::default(),
                );
                #[cfg(unix)]
                unix::record_swap_counters(output, &swap);
            }
            Err(error) => {
                emit(HostMetricsScrapeDetailError {
                    message: "Failed to load swap info.",
                    error,
                });
            }
        }
    }
}
