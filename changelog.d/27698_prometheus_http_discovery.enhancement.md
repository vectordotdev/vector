The `prometheus_scrape` source can now refresh scrape targets and labels from Prometheus
HTTP service discovery endpoints without a configuration reload. Use `http` entries in
`targets` alongside static URLs or Kubernetes Pod discovery.

authors: tot19
