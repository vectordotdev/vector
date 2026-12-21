The `prometheus_exporter`, `prometheus_remote_write`, `influxdb_metrics`, and `greptimedb_metrics` sinks now report the right count and quantiles for a distribution whose sample rates add up to more than 4294967295. Before, the count wrapped around.

authors: JinchengCao
