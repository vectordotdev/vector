The `prometheus_scrape` source now supports `send_stale_markers` for static targets. When enabled, it uses scrape timestamps for all samples and emits a Prometheus stale marker once when a gauge or counter disappears or a scrape fails. The option defaults to `false`.

authors: loglapa
