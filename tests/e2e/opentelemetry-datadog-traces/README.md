# Cross-format OTLP to Datadog Traces validation

This manual E2E test validates RFC 25329 cross-format trace routing from the
`opentelemetry` source (`use_otlp_decoding: true`) to the `datadog_traces` sink,
using the 14-service [OpenTelemetry Demo 3.1.0](https://github.com/open-telemetry/opentelemetry-demo/tree/3.1.0)
workload and a live Datadog Agent (`7.84.6`) OTLP ingest side-by-side.

## Pipeline

- The ingress OTel Collector receives OTLP traces from the 14-service OTel Demo and
  fans them out to three destinations:
  1. `input.jsonl` (raw OTLP capture)
  2. Vector (`opentelemetry` source -> `datadog_traces` sink -> `fakeintake-vector`)
  3. Datadog Agent (`otlp_config` HTTP receiver -> `fakeintake-agent`)

## Hybrid validation

The [Rust test](../datadog/otlp_traces/mod.rs) splits assertions along the RFC's own
boundary (`rfcs/2026-04-29-25329-trace-data-model/datadog-mapping.md`):

1. **RFC-specified fields (hard check against `input.jsonl`):** 100% span completeness,
   128-bit trace IDs and `_dd.p.tid`, `span.kind`, `error` and `error.message`, timing,
   `Resource.attributes` flattening with span-wins tie-breaking, `meta`/`metrics`
   partitioning, native `SpanEvent`/`SpanLink` protobuf fields, `TracerPayload`
   `hostname`/`env`, `AgentPayload` proto3 defaults, and `TraceChunk` `AutoKeep`
   default priority.
2. **Agent-deferred derivations (hard check against `fakeintake-agent`):** `Span.type`
   (`SpanKind2Type`), `Span.resource`, and the six `TracerPayload` semantic-convention
   scalars (`containerID`, `languageName`, `languageVersion`, `tracerVersion`,
   `runtimeID`, `appVersion`), matched by `(trace_id, span_id)`.
3. **Informational diff report (non-blocking):** Any other field or tag differences
   between `fakeintake-agent` and `fakeintake-vector` are grouped by key and written
   to `summary.md` and `agent_vs_vector_diff.txt` in the evidence volume.

## Running

```shell
cargo vdev e2e run opentelemetry-datadog-traces --always-show-logs
```
