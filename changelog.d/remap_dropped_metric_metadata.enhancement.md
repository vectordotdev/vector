The `remap` transform now adds `%vector.dropped` to metrics that it sends to the `dropped` output, as it already does
for logs that use the Vector namespace. It has the `reason`, `message`, `component_id`, `component_type`, and
`component_kind`, so a `remap` transform that takes the `dropped` output can read the error with
`%vector.dropped.message`. The `metadata.dropped.*` tags are unchanged.

authors: JinchengCao
