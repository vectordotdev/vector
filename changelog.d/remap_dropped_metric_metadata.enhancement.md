The `remap` transform now adds `%remap.dropped` to metrics that it sends to the `dropped` output. It's the object that
logs get, with the `reason`, `message`, `component_id`, `component_type`, and `component_kind`, so a `remap` transform
that takes the `dropped` output can read the error with `%remap.dropped.message`. The `metadata.dropped.*` tags are
unchanged.

authors: JinchengCao
