HTTP server sources (`datadog_agent`, `http_server`, `splunk_hec`, `opentelemetry`, `aws_kinesis_firehose`, and others built on them) now register their `http_server_*` request and response metrics once per method, path and status instead of on every request. This lowers CPU usage per request.

authors: armleth
