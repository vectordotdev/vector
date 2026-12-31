The `prometheus_scrape` source now supports `send_stale_markers` for static targets. When enabled, it uses scrape timestamps for gauges and counters and emits a Prometheus stale marker once when a series disappears or a scrape fails. The option defaults to `false`.

authors: loglapa
