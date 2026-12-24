use std::io;

use heim::{
    disk::{Partition, Usage},
    memory::{Swap, os::SwapExt},
    units::{information::byte, ratio::ratio},
};
use nix::sys::statvfs::statvfs;
use vector_lib::{
    event::MetricTags,
    internal_event::{CounterName, GaugeName},
};

use super::{MetricsBuffer, filter_result_sync};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
pub(in crate::sources::host_metrics) use linux::host_metrics;
#[cfg(target_os = "macos")]
pub(in crate::sources::host_metrics) use macos::host_metrics;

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

#[allow(
    clippy::cast_lossless,
    clippy::cast_precision_loss,
    reason = "Native inode counter widths differ across platforms; preserve conversion of filesystem counters to floating-point metrics. https://github.com/vectordotdev/vector/issues/23659"
)]
pub(super) fn record_filesystem_metrics(
    output: &mut MetricsBuffer,
    partition: &Partition,
    usage: &Usage,
    tags: MetricTags,
) {
    output.gauge(
        GaugeName::FilesystemUsedRatio,
        f64::from(usage.ratio().get::<ratio>()),
        tags.clone(),
    );

    // inode metrics via a second statvfs call - heim's Usage wraps
    // libc::statvfs internally but doesn't expose inode fields
    // (f_files, f_ffree). the kernel caches statvfs for local
    // filesystems so the overhead is negligible, but network mounts
    // may pay a small extra cost.
    if let Ok(stat) = statvfs(partition.mount_point()) {
        let inodes_total = stat.files() as f64;
        let inodes_free = stat.files_free() as f64;
        let inodes_used = (inodes_total - inodes_free).max(0.0);
        let inodes_used_ratio = if inodes_total > 0.0 {
            inodes_used / inodes_total
        } else {
            0.0
        };

        output.gauge(GaugeName::FilesystemInodesTotal, inodes_total, tags.clone());
        output.gauge(GaugeName::FilesystemInodesFree, inodes_free, tags.clone());
        output.gauge(GaugeName::FilesystemInodesUsed, inodes_used, tags.clone());
        output.gauge(
            GaugeName::FilesystemInodesUsedRatio,
            inodes_used_ratio,
            tags,
        );
    }
}

#[allow(
    clippy::cast_precision_loss,
    reason = "Preserve the existing conversion of source counters to floating-point metrics. https://github.com/vectordotdev/vector/issues/23659"
)]
pub(super) fn record_swap_counters(output: &mut MetricsBuffer, swap: &Swap) {
    output.counter(
        CounterName::MemorySwappedInBytesTotal,
        swap.sin().map_or(0, |swap| swap.get::<byte>()) as f64,
        MetricTags::default(),
    );
    output.counter(
        CounterName::MemorySwappedOutBytesTotal,
        swap.sout().map_or(0, |swap| swap.get::<byte>()) as f64,
        MetricTags::default(),
    );
}
