use std::collections::HashMap;

use heim::{
    memory::{Memory, os::linux::MemoryExt},
    units::information::byte,
};
use vector_lib::{
    event::MetricTags,
    internal_event::{CounterName, GaugeName, emit},
};

use crate::{
    internal_events::HostMetricsScrapeDetailError,
    sources::host_metrics::{HostMetrics, MetricsBuffer},
};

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
        GaugeName::MemoryBuffersBytes,
        memory.buffers().get::<byte>() as f64,
        MetricTags::default(),
    );
    output.gauge(
        GaugeName::MemoryCachedBytes,
        memory.cached().get::<byte>() as f64,
        MetricTags::default(),
    );
    output.gauge(
        GaugeName::MemorySharedBytes,
        memory.shared().get::<byte>() as f64,
        MetricTags::default(),
    );
    output.gauge(
        GaugeName::MemoryUsedBytes,
        memory.used().get::<byte>() as f64,
        MetricTags::default(),
    );
}

#[allow(
    clippy::cast_precision_loss,
    reason = "Preserve the conversion of Linux vmstat counters to floating-point metrics. https://github.com/vectordotdev/vector/issues/23659"
)]
fn record_vmstat_metrics(stats: &HashMap<String, i64>, output: &mut MetricsBuffer) {
    output.name = "memory";

    if let Some(&oom_kill) = stats.get("oom_kill") {
        output.counter(
            CounterName::MemoryOomKillEventsTotal,
            oom_kill as f64,
            MetricTags::default(),
        );
    }
}

impl HostMetrics {
    pub async fn vmstat_metrics(&self, output: &mut MetricsBuffer) {
        // Spawn blocking task to avoid blocking the async runtime with synchronous I/O
        let result = tokio::task::spawn_blocking(procfs::vmstat)
            .await
            .unwrap_or_else(|join_error| {
                Err(procfs::ProcError::Other(format!(
                    "Failed to join blocking task: {join_error}"
                )))
            });

        match result {
            Ok(stats) => record_vmstat_metrics(&stats, output),
            Err(error) => {
                emit(HostMetricsScrapeDetailError {
                    message: "Failed to load vmstat info.",
                    error,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use vector_lib::internal_event::CounterName;

    use super::record_vmstat_metrics;
    use crate::event::metric::MetricValue;
    use crate::sources::host_metrics::MetricsBuffer;

    #[test]
    fn generates_vmstat_oom_kill_metric() {
        let stats = HashMap::from([("oom_kill".to_owned(), 7)]);
        let mut buffer = MetricsBuffer::new(None);
        record_vmstat_metrics(&stats, &mut buffer);
        let metrics = buffer.into_metrics();

        assert_eq!(metrics.len(), 1);

        let metric = &metrics[0];
        assert_eq!(
            metric.name(),
            CounterName::MemoryOomKillEventsTotal.into_str()
        );
        assert_eq!(metric.value(), &MetricValue::Counter { value: 7.0 });

        let tags = metric.tags().expect("metric must have tags");
        assert_eq!(tags.get("collector"), Some("memory"));
    }
}
