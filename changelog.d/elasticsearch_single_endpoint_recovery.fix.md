The `elasticsearch` and `opensearch` sinks now recover faster after an outage when only one endpoint is configured. Previously, the sink could wait up to an hour after the endpoint was available again before it sent events. The wait is now at most `request.retry_max_duration_secs` (30 seconds by default), unless `distribution` is set.

authors: GustavFredrikson
