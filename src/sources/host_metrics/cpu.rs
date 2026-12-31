use std::io;

use vector_lib::{
    event::MetricTags,
    internal_event::{CounterName, GaugeName, emit},
    metric_tags,
};

use super::{HostMetrics, MetricsBuffer, filter_result_sync};
use crate::internal_events::{HostMetricsScrapeDetailError, HostMetricsScrapeError};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

const MODE: &str = "mode";
const CPU_SECS_TOTAL: CounterName = CounterName::CpuSecondsTotal;
const LOGICAL_CPUS: GaugeName = GaugeName::LogicalCpus;
const PHYSICAL_CPUS: GaugeName = GaugeName::PhysicalCpus;

#[derive(Debug, PartialEq)]
struct CpuTimes {
    idle: f64,
    #[cfg(target_os = "linux")]
    io_wait: f64,
    #[cfg(target_os = "linux")]
    nice: f64,
    system: f64,
    user: f64,
}

impl HostMetrics {
    #[cfg(target_os = "linux")]
    pub(super) async fn cpu_metrics(&self, output: &mut MetricsBuffer) {
        let (times, logical, physical) = tokio::join!(
            linux::times(&self.procfs_root),
            linux::logical_count(&self.procfs_root),
            linux::physical_count(self.procfs_root.clone(), self.sysfs_root.clone()),
        );
        record_cpu_metrics(output, times, logical, physical);
    }

    #[cfg(target_os = "macos")]
    pub(super) fn cpu_metrics(output: &mut MetricsBuffer) {
        record_cpu_metrics(
            output,
            macos::times(),
            macos::count(c"hw.logicalcpu"),
            macos::count(c"hw.physicalcpu").map(Some),
        );
    }

    #[cfg(windows)]
    pub(super) fn cpu_metrics(output: &mut MetricsBuffer) {
        record_cpu_metrics(
            output,
            windows::times(),
            windows::logical_count(),
            Ok(sysinfo::System::physical_core_count().filter(|&count| count > 0)),
        );
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "Preserve the existing floating-point representation of CPU count gauges."
)]
fn record_cpu_metrics(
    output: &mut MetricsBuffer,
    times: io::Result<Vec<CpuTimes>>,
    logical: io::Result<usize>,
    physical: io::Result<Option<usize>>,
) {
    if let Some(times) = filter_result_sync(times, "Failed to load CPU times.") {
        output.name = "cpu";
        for (index, times) in times.into_iter().enumerate() {
            let tags = |mode: &str| metric_tags!(MODE => mode, "cpu" => index.to_string());
            output.counter(CPU_SECS_TOTAL, times.idle, tags("idle"));
            #[cfg(target_os = "linux")]
            {
                output.counter(CPU_SECS_TOTAL, times.io_wait, tags("io_wait"));
                output.counter(CPU_SECS_TOTAL, times.nice, tags("nice"));
            }
            output.counter(CPU_SECS_TOTAL, times.system, tags("system"));
            output.counter(CPU_SECS_TOTAL, times.user, tags("user"));
        }
    }

    if let Some(count) = filter_result_sync(logical, "Failed to load logical CPU count.") {
        output.gauge(LOGICAL_CPUS, count as f64, MetricTags::default());
    }
    match physical {
        Ok(Some(count)) => output.gauge(PHYSICAL_CPUS, count as f64, MetricTags::default()),
        Ok(None) => emit(HostMetricsScrapeError {
            message: "Unable to determine physical CPU count.",
        }),
        Err(error) => emit(HostMetricsScrapeDetailError {
            message: "Failed to load physical CPU count.",
            error,
        }),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use std::fs::{create_dir, create_dir_all, write};

    #[cfg(target_os = "linux")]
    use indoc::formatdoc;
    use vector_lib::event::{MetricKind, MetricValue};

    use super::{
        super::{Collector, HostMetrics, HostMetricsConfig},
        CPU_SECS_TOTAL, LOGICAL_CPUS, MODE, PHYSICAL_CPUS,
    };
    #[cfg(target_os = "linux")]
    use super::{
        super::{LinuxRoots, MetricsBuffer},
        linux::ticks_per_second,
    };

    #[tokio::test]
    async fn generates_cpu_metrics() {
        let metrics = HostMetrics::new(HostMetricsConfig {
            collectors: Some(vec![Collector::Cpu]),
            ..Default::default()
        })
        .capture_metrics()
        .await;

        let mut has_cpu_time = false;
        let mut physical_cpus = 0;
        let mut logical_cpus = 0;
        for metric in metrics {
            match metric.name() {
                name if name == CPU_SECS_TOTAL.into_str() => {
                    assert_eq!(metric.kind(), MetricKind::Absolute);
                    let MetricValue::Counter { value } = metric.value() else {
                        panic!("expected a CPU time counter");
                    };
                    assert!(value.is_finite() && *value >= 0.0);
                    has_cpu_time |= *value > 0.0;
                    assert!(metric.tag_value(MODE).is_some());
                    assert!(metric.tag_value("cpu").is_some());
                }
                name if name == PHYSICAL_CPUS.into_str() => physical_cpus += 1,
                name if name == LOGICAL_CPUS.into_str() => logical_cpus += 1,
                name => panic!("unrecognized CPU metric {name}"),
            }
        }
        assert!(
            has_cpu_time,
            "the first scrape should contain cumulative CPU time"
        );
        assert_eq!(logical_cpus, 1);
        assert_eq!(physical_cpus, 1);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn first_scrape_uses_configured_roots_for_cumulative_cpu_metrics() {
        let root = tempfile::tempdir().unwrap();
        let roots = LinuxRoots {
            procfs: root.path().join("proc"),
            sysfs: root.path().join("sys"),
        };
        create_dir(&roots.procfs).unwrap();
        let ticks = ticks_per_second().unwrap();
        write(
            roots.procfs.join("stat"),
            formatdoc!(
                "
                cpu  999 999 999 999 999
                cpu0 {} {} {} {} {}
                cpu1 malformed 0 0 0 0
                cpu7 {} {} {} {}
                btime malformed
                ",
                ticks * 21,
                ticks * 2,
                ticks * 3,
                ticks * 4,
                ticks * 5,
                ticks * 11,
                ticks * 12,
                ticks * 13,
                ticks * 14,
            ),
        )
        .unwrap();
        for (cpu, core) in [(0, "0"), (1, "0"), (7, "1")] {
            let topology = roots
                .sysfs
                .join(format!("devices/system/cpu/cpu{cpu}/topology"));
            create_dir_all(&topology).unwrap();
            write(topology.join("core_id"), core).unwrap();
        }

        // A fresh collector has no previous scrape from which to derive CPU usage.
        for _ in 0..2 {
            let mut buffer = MetricsBuffer::new(None);
            HostMetrics::with_roots(HostMetricsConfig::default(), &roots)
                .cpu_metrics(&mut buffer)
                .await;
            let metrics = buffer.into_metrics();
            let counters = metrics
                .iter()
                .filter(|metric| metric.name() == CPU_SECS_TOTAL.into_str())
                .collect::<Vec<_>>();
            let expected = [
                ("0", "idle", 4.0),
                ("0", "io_wait", 5.0),
                ("0", "nice", 2.0),
                ("0", "system", 3.0),
                ("0", "user", 21.0),
                ("1", "idle", 14.0),
                ("1", "io_wait", 0.0),
                ("1", "nice", 12.0),
                ("1", "system", 13.0),
                ("1", "user", 11.0),
            ];
            assert_eq!(counters.len(), expected.len());
            for (metric, (cpu, mode, value)) in counters.into_iter().zip(expected) {
                assert_eq!(metric.kind(), MetricKind::Absolute);
                assert_eq!(metric.tag_value("cpu").as_deref(), Some(cpu));
                assert_eq!(metric.tag_value(MODE).as_deref(), Some(mode));
                assert_eq!(metric.value(), &MetricValue::Counter { value });
            }
            let physical_cpus = metrics
                .iter()
                .find(|metric| metric.name() == PHYSICAL_CPUS.into_str())
                .unwrap();
            assert_eq!(physical_cpus.value(), &MetricValue::Gauge { value: 2.0 });
        }
    }
}
