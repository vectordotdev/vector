use windows::Win32::System::SystemInformation::{GetSystemTimeAsFileTime, GetTickCount64};

use super::{MetricsBuffer, record_host_metrics};

#[expect(
    clippy::cast_precision_loss,
    reason = "Preserve the existing Windows clock conversions."
)]
pub(in crate::sources::host_metrics) fn host_metrics(output: &mut MetricsBuffer) {
    // SAFETY: Both system clock calls take no caller-provided pointers.
    let (uptime_ms, filetime) = unsafe { (GetTickCount64(), GetSystemTimeAsFileTime()) };
    let ticks = (u64::from(filetime.dwHighDateTime) << 32) | u64::from(filetime.dwLowDateTime);

    // Preserve the historical Windows boot_time value during the backend migration.
    let boot_time = ticks as f64 / 10_000_000.0 - 11_644_473_600.0;
    record_host_metrics(output, Ok(uptime_ms as f64 / 1000.0), Ok(boot_time));
}
