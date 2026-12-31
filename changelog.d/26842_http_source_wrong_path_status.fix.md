The `http_server`, `heroku_logs`, and `prometheus_remote_write` sources now respond with `404 Not Found` to a request for an unknown path. Previously, they often responded with `405 Method Not Allowed`. These sources and `prometheus_pushgateway` also no longer log requests with a wrong path or method as internal errors, or count them in `component_errors_total`. Such requests are still counted by status code in `http_server_responses_sent_total`.

authors: palash1031
