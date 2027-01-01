HTTP-based sources (`http_server`, `datadog_agent`, `splunk_hec`, `opentelemetry`, `aws_kinesis_firehose`) and the `prometheus_exporter` sink no longer stop when accepting a connection fails, for example with "Too many open files". They log the error, wait one second, and keep serving. They still stop if the listening socket itself becomes unusable.

authors: dd-sebastien-lb
