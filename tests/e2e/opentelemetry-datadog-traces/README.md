# Cross-format OTLP to Datadog Traces validation

This manual E2E test validates RFC 25329 cross-format trace routing from the
`opentelemetry` source (`use_otlp_decoding: true`) to the `datadog_traces` sink,
using the 14-service [OpenTelemetry Demo 3.1.0](https://github.com/open-telemetry/opentelemetry-demo/tree/3.1.0)
workload and a live Datadog Agent (`7.84.6`) OTLP ingest side-by-side.

The [suite Compose file](config/compose.yaml) includes the
[shared Demo services](../opentelemetry-common/demo/compose.yaml), which use the shared
[feature flags](../opentelemetry-common/demo/demo.flagd.json),
[database initialization](../opentelemetry-common/demo/init.sql), and
[product-catalog OTel configuration](../opentelemetry-common/demo/otel-config.yml).
The load generator's [scenario](data/scenario.py) and the pipeline remain suite-specific.

## Pipeline

```mermaid
flowchart TB
    demo["OTel Demo App<br/><br/>14 services, 11 languages<br/>~660 spans / run<br/>HTTP, gRPC, Kafka, SQL, Redis, errors"] --> ingress["OTel Collector<br/>input"]
    ingress -.-> input
    ingress -->|"OTLP/HTTP"| vector
    ingress -->|"OTLP/HTTP"| agent["Datadog Agent 7.84.6<br/>otlp_config HTTP :4318"]
    subgraph vector["Vector"]
        source["opentelemetry source<br/>use_otlp_decoding: true"] -->|"No transforms"| sink["datadog_traces sink"]
    end
    vector --> vec_out
    agent --> agent_out
    subgraph validation["Rust validation · after the run"]
        input["input.jsonl<br/>raw OTLP capture"]
        vec_out["fakeintake-vector<br/>Vector AgentPayloads"]
        agent_out["fakeintake-agent<br/>Agent AgentPayloads"]
        rfc_check["RFC-specified check (hard)<br/><br/>IDs, _dd.p.tid, span.kind, error,<br/>events/links, resource flattening,<br/>AgentPayload defaults, AutoKeep"]
        agent_check["Agent-deferred check (hard)<br/><br/>Span.type, Span.resource,<br/>TracerPayload semconv scalars"]
        info_diff["Other Agent vs Vector diffs<br/><br/>Non-blocking summary in<br/>summary.md"]
    end
    input --> rfc_check
    vec_out --> rfc_check
    vec_out --> agent_check
    agent_out --> agent_check
    vec_out --> info_diff
    agent_out --> info_diff

    classDef app fill:#ffdfb8,stroke:#c76b15,color:#482909
    classDef collector fill:#d5eaff,stroke:#3377b5,color:#173956
    classDef vectorNode fill:#e9dcff,stroke:#8050c2,color:#402466
    classDef capture fill:#d6f3f2,stroke:#248c91,color:#164e52
    classDef check fill:#dff2db,stroke:#4d9251,color:#234b27
    class demo app
    class ingress,agent collector
    class source,sink vectorNode
    class input,vec_out,agent_out capture
    class rfc_check,agent_check,info_diff check
```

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

In CI, a Vector-team member can submit a PR review starting with
`/ci-run-e2e-opentelemetry-datadog-traces` to test the reviewed commit, or
`/ci-run-e2e-trace-model` to also run the [Datadog Agent trace test](../datadog-traces/README.md)
and [multiservice OpenTelemetry test](../opentelemetry-traces-multiservice/README.md).
Read the results on the CI job's summary page or download the
`otel-datadog-traces-<commit>` artifact.
