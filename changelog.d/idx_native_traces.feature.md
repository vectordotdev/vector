The `datadog_agent` source can keep indexed traces in their native event layout, and the `datadog_traces` sink sends that layout back as indexed tracer payloads.

`idx_traces_layout` defaults to `legacy`, which converts indexed traces into the same events as the legacy format. `native` keeps one event per chunk, with indexed field types, and marks it so the sink encodes it as `idxTracerPayloads`. An unset tag becomes an empty string, and an unset span attribute is omitted. Legacy trace events stay on the existing encoder. APM stats for native events use the legacy projection of the same data.

`max_trace_expansion_bytes` now also counts object keys and the intermediate values built while decoding each indexed payload, including with the default `legacy` layout. A request that was close to the limit before can now be rejected with HTTP 422. Raise the limit if that happens after upgrading.

authors: bruceg
