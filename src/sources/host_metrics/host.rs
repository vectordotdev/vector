use std::io;
#[cfg(target_os = "linux")]
use std::path::Path;

use vector_lib::{event::MetricTags, internal_event::GaugeName};

use super::{MetricsBuffer, filter_result_sync};

#[cfg(unix)]
#[expect(
    clippy::cast_possible_truncation,
    reason = "Preserve the existing f32 representation of load averages."
)]
pub(super) fn loadavg_metrics(output: &mut MetricsBuffer) {
    output.name = "load";
    let mut averages = [0.0; 3];
    // SAFETY: The array provides space for three doubles.
    let count = unsafe { libc::getloadavg(averages.as_mut_ptr(), 3) };
    let result = if count == 3 {
        Ok(averages)
    } else {
        Err(io::Error::last_os_error())
    };
    if let Some(values) = filter_result_sync(result, "Failed to load average info") {
        for (name, value) in [GaugeName::Load1, GaugeName::Load5, GaugeName::Load15]
            .into_iter()
            .zip(values)
        {
            output.gauge(name, f64::from(value as f32), MetricTags::default());
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) async fn host_metrics(output: &mut MetricsBuffer, procfs_root: &Path) {
    let (uptime, boot_time) = tokio::join!(uptime(procfs_root), boot_time(procfs_root));
    record_host_metrics(output, uptime, boot_time);
}

#[cfg(target_os = "linux")]
async fn uptime(procfs_root: &Path) -> io::Result<f64> {
    let contents = tokio::fs::read_to_string(procfs_root.join("uptime")).await?;
    contents
        .split_ascii_whitespace()
        .next()
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid procfs uptime"))
}

#[cfg(target_os = "linux")]
async fn boot_time(procfs_root: &Path) -> io::Result<f64> {
    let contents = tokio::fs::read_to_string(procfs_root.join("stat")).await?;
    contents
        .lines()
        .find_map(|line| line.strip_prefix("btime "))
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid procfs boot time"))
}

#[cfg(target_os = "macos")]
pub(super) fn host_metrics(output: &mut MetricsBuffer) {
    record_host_metrics(output, uptime(), boot_time());
}

#[cfg(target_os = "macos")]
#[expect(
    clippy::cast_precision_loss,
    reason = "Expose fractional system uptime as a floating-point gauge."
)]
fn uptime() -> io::Result<f64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: The output points to an initialized timespec.
    if unsafe { libc::clock_gettime(libc::CLOCK_UPTIME_RAW, &raw mut time) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(time.tv_sec as f64 + time.tv_nsec as f64 / 1_000_000_000.0)
}

#[cfg(target_os = "macos")]
#[expect(
    clippy::cast_precision_loss,
    reason = "Expose the Unix boot timestamp as a floating-point gauge."
)]
fn boot_time() -> io::Result<f64> {
    let mut name = [libc::CTL_KERN, libc::KERN_BOOTTIME];
    let mut time = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut length = std::mem::size_of_val(&time);
    // SAFETY: The MIB has two elements and the output buffer is one timeval.
    let result = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            2,
            (&raw mut time).cast(),
            &raw mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    if length != std::mem::size_of_val(&time) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid sysctl boot time",
        ));
    }
    Ok(time.tv_sec as f64 + f64::from(time.tv_usec) / 1_000_000.0)
}

#[cfg(windows)]
#[expect(
    clippy::cast_precision_loss,
    reason = "Preserve the existing Windows clock conversions."
)]
pub(super) fn host_metrics(output: &mut MetricsBuffer) {
    use windows::Win32::System::SystemInformation::{GetSystemTimeAsFileTime, GetTickCount64};

    // SAFETY: Both system clock calls take no caller-provided pointers.
    let (uptime_ms, filetime) = unsafe { (GetTickCount64(), GetSystemTimeAsFileTime()) };
    let ticks = (u64::from(filetime.dwHighDateTime) << 32) | u64::from(filetime.dwLowDateTime);

    // Preserve the historical Windows boot_time value during the backend migration.
    let boot_time = ticks as f64 / 10_000_000.0 - 11_644_473_600.0;
    record_host_metrics(output, Ok(uptime_ms as f64 / 1000.0), Ok(boot_time));
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn record_host_metrics(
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
