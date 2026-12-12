The `prometheus_remote_write` source now skips histogram and summary series with a NaN count when `skip_nan_values` is enabled. Before, a NaN `_count` or `_bucket` sample, such as a stale marker, made Vector reject the whole request with an HTTP 400 error.

authors: VanshajPoonia
