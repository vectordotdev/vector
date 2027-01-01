use std::{io, path::Path};

use super::super::{MetricsBuffer, host::record_host_metrics};

pub(in crate::sources::host_metrics) async fn host_metrics(
    output: &mut MetricsBuffer,
    procfs_root: &Path,
) {
    let (uptime, boot_time) = tokio::join!(uptime(procfs_root), boot_time(procfs_root));
    record_host_metrics(output, uptime, boot_time);
}

async fn uptime(procfs_root: &Path) -> io::Result<f64> {
    let contents = tokio::fs::read_to_string(procfs_root.join("uptime")).await?;
    contents
        .split_ascii_whitespace()
        .next()
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid procfs uptime"))
}

async fn boot_time(procfs_root: &Path) -> io::Result<f64> {
    let contents = tokio::fs::read_to_string(procfs_root.join("stat")).await?;
    contents
        .lines()
        .find_map(|line| line.strip_prefix("btime "))
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid procfs boot time"))
}
