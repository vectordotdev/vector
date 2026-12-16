The `datadog_agent` source can emit traces in the idx-native event layout, and the `datadog_traces` sink sends that layout as indexed tracer payloads.

`traces_layout` defaults to `legacy`, which emits the legacy Datadog trace event shape for both legacy and indexed traces. `native` emits one event per chunk in the idx-native layout for both legacy and indexed traces, preserving indexed field types and separate chunk, payload, and agent tag levels, and marks each event so the sink encodes it as `idxTracerPayloads`. For indexed payloads, an unset tag becomes an empty string, and an unset span attribute is omitted. Legacy trace events stay on the existing encoder. APM stats for native events use the legacy projection of the same data.

`max_trace_expansion_bytes` now also counts object keys and the intermediate values built while decoding each indexed payload, including with the default `legacy` layout. A request that was close to the limit before can now be rejected with HTTP 422. Raise the limit if that happens after upgrading.

authors: bruceg tessneau
