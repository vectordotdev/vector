Fixed wrong counts and quantiles in the `prometheus_remote_write`, `greptimedb_metrics`, and `influxdb_metrics` sinks for distributions whose sample rates add up to more than 4294967295. For `influxdb_metrics`, the fix applies to the statistics calculated after batching, so the rates of samples with the same value can still overflow when a batch merges them.

authors: JinchengCao
