The `prometheus_exporter` sink now ingests metrics in batches and updates existing series in place, improving throughput for high-volume counter and histogram workloads without changing scrape output.

authors: V3sr
