The `elasticsearch` and `opensearch` sinks no longer use the endpoint circuit breaker when only one endpoint is configured. Previously, a sink with a single endpoint could wait up to an hour after an outage before it sent events again. Failed requests are now retried according to the `request` options. The `distribution` options only apply when multiple endpoints are configured.

authors: GustavFredrikson
