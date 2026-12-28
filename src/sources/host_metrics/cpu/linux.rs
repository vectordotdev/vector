use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    str::SplitAsciiWhitespace,
};

use super::{CpuTimes, filter_result_sync};

fn processor_fields(line: &str) -> Option<SplitAsciiWhitespace<'_>> {
    let mut fields = line.split_ascii_whitespace();
    let id = fields.next()?.strip_prefix("cpu")?;
    (!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())).then_some(fields)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "Preserve the existing floating-point conversion from CPU ticks to seconds."
)]
fn parse_times(
    mut fields: SplitAsciiWhitespace<'_>,
    ticks_per_second: u64,
) -> io::Result<CpuTimes> {
    let seconds = |value: &str| {
        value
            .parse::<u64>()
            .map(|ticks| ticks as f64 / ticks_per_second as f64)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    };
    let mut next_seconds = || {
        seconds(
            fields
                .next()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing CPU time"))?,
        )
    };
    let user = next_seconds()?;
    let nice = next_seconds()?;
    let system = next_seconds()?;
    let idle = next_seconds()?;
    let io_wait = fields.next().map(seconds).transpose()?.unwrap_or(0.0);
    Ok(CpuTimes {
        idle,
        io_wait,
        nice,
        system,
        user,
    })
}

pub(super) fn ticks_per_second() -> io::Result<u64> {
    // A custom procfs root can be readable even when the local procfs is absent.
    // SAFETY: This sysconf selector takes no pointer arguments.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    u64::try_from(ticks)
        .ok()
        .filter(|&ticks| ticks > 0)
        .ok_or_else(|| io::Error::other(format!("sysconf(_SC_CLK_TCK) returned {ticks}")))
}

pub(super) async fn times(procfs_root: &Path) -> io::Result<Vec<CpuTimes>> {
    let stat = tokio::fs::read_to_string(procfs_root.join("stat")).await?;
    let tick_rate = ticks_per_second()?;
    Ok(stat
        .lines()
        .filter_map(processor_fields)
        .filter_map(|fields| {
            filter_result_sync(
                parse_times(fields, tick_rate),
                "Failed to load/parse CPU time.",
            )
        })
        .collect())
}

pub(super) async fn logical_count(procfs_root: &Path) -> io::Result<usize> {
    // SAFETY: This sysconf selector takes no pointer arguments.
    let online = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    if let Ok(count) = usize::try_from(online) {
        return Ok(count);
    }
    if let Ok(cpuinfo) = tokio::fs::read_to_string(procfs_root.join("cpuinfo")).await {
        return Ok(cpuinfo
            .lines()
            .filter(|line| line.starts_with("processor"))
            .count());
    }
    let stat = tokio::fs::read_to_string(procfs_root.join("stat")).await?;
    Ok(stat
        .lines()
        .filter(|line| processor_fields(line).is_some())
        .count())
}

pub(super) async fn physical_count(
    procfs_root: PathBuf,
    sysfs_root: PathBuf,
) -> io::Result<Option<usize>> {
    tokio::task::spawn_blocking(move || {
        if let Ok(Some(count)) = topology_count(&sysfs_root) {
            return Ok(Some(count));
        }
        let info = fs::read_to_string(procfs_root.join("cpuinfo"))?;
        let mut cores = HashSet::new();
        for processor in info.split("\n\n") {
            let mut package = None;
            let mut core = None;
            for (name, value) in processor.lines().filter_map(|line| line.split_once(':')) {
                match name.trim() {
                    "physical id" => package = value.trim().parse::<u64>().ok(),
                    "core id" => core = value.trim().parse::<u64>().ok(),
                    _ => {}
                }
            }
            if let Some(pair) = package.zip(core) {
                cores.insert(pair);
            }
        }
        Ok((!cores.is_empty()).then_some(cores.len()))
    })
    .await
    .map_err(io::Error::other)?
}

fn topology_count(sysfs_root: &Path) -> io::Result<Option<usize>> {
    let entries = fs::read_dir(sysfs_root.join("devices/system/cpu"))?;
    let mut cores = HashSet::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|name| name.strip_prefix("cpu")) else {
            continue;
        };
        if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let core_id = match fs::read_to_string(entry.path().join("topology/core_id")) {
            Ok(core_id) => core_id,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        // Preserve the existing sysfs count of distinct core IDs.
        cores.insert(
            core_id
                .trim()
                .parse::<u64>()
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
        );
    }
    Ok((!cores.is_empty()).then_some(cores.len()))
}
