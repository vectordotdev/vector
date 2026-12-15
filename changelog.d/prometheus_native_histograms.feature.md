Added support for Prometheus native histograms (sparse/exponential histograms).

The `prometheus_remote_write` source now accepts native histograms with exponential
schemas from -4 through 8 sent via Prometheus Remote Write v1, preserving their full
resolution and sparse bucket representation. The `prometheus_remote_write` sink
emits native histograms directly, enabling lossless pass-through between
Prometheus-compatible systems when configured with `batch.aggregate: false` to
preserve multiple timestamps per series.

Sinks that do not natively support this format, such as the `prometheus_exporter`
text exposition format, InfluxDB, GreptimeDB, and Datadog, drop native histogram
metrics.

authors: l1n sanjams2 laflechejonathan
