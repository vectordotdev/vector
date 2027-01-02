The `datadog_agent` source now reports metric series dropped for having an unspecified or unknown
type as errors: each dropped series is logged at the `error` level and increments
`component_errors_total` with `error_code="unsupported_metric_type"`. Previously, these drops were
only logged as a warning. The series are still dropped, as before.

authors: jackie8c
