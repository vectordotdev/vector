#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::io;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use vector_lib::{event::MetricTags, internal_event::GaugeName};

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use super::{MetricsBuffer, filter_result_sync};

#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub(super) use self::windows::host_metrics;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) use super::unix::host_metrics;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(super) fn record_host_metrics(
    output: &mut MetricsBuffer,
    uptime: io::Result<f64>,
    boot_time: io::Result<f64>,
) {
    output.name = "host";
    if let Some(value) = filter_result_sync(uptime, "Failed to load host uptime info") {
        output.gauge(GaugeName::Uptime, value, MetricTags::default());
    }
    if let Some(value) = filter_result_sync(boot_time, "Failed to load host boot time info") {
        output.gauge(GaugeName::BootTime, value, MetricTags::default());
    }
}
