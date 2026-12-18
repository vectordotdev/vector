The `prometheus_scrape` source can now scrape metrics from Unix sockets over HTTP. An `endpoints`
entry with `socket_path` scrapes that socket, and its optional `metrics_path` defaults to `/metrics`.

authors: weriomat
