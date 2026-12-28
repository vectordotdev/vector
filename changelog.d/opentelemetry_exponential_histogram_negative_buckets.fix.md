The `opentelemetry` source now orders the negative buckets of exponential histograms by increasing upper limit. Before, they came in decreasing order, so sinks that add up buckets in order, such as `prometheus_exporter`, reported wrong cumulative counts.

authors: JinchengCao
