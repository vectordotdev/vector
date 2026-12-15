# Datadog Agent trace validation

This E2E test checks that Vector relays native Datadog tracer traffic from a real
Datadog Agent, comparing each span and its Agent envelope, tracer metadata and chunk
context against the RFC model's expected output. It provides evidence for the
[trace model RFC](../../../rfcs/2026-04-29-25329-trace-data-model.md) migration PRs on the
Datadog side, as the
[multiservice OpenTelemetry test](../opentelemetry-traces-multiservice/README.md) does for
OTLP.

## Input and destination

```mermaid
flowchart TB
    app["Checkout app<br/><br/>3 services, 3 native tracers<br/>Python, Node, Rust<br/>6 checkouts, ~114 spans / run<br/>errors, links, events"] --> agent["Datadog Agent<br/>7.84.6"]
    agent -->|"apm_dd_url"| input
    agent -->|"additional_endpoints"| vector
    subgraph vector["Vector"]
        source["datadog_agent source"] -->|"No transforms"| sink["datadog_traces sink"]
    end
    vector --> output
    subgraph validation["Rust validation · after the run"]
        input["fakeintake-agent<br/>input payloads"]
        output["fakeintake-vector<br/>output payloads"]
        coverage["Input must be rich enough<br/><br/>Every tracer, service and trace shape<br/>the test requires must appear"]
        preservation["Every span record must come out<br/>with expected fields and multiplicity<br/><br/>Agent envelope, tracer metadata,<br/>chunk context and span, unchanged<br/>apart from _dd.p.tid normalization"]
    end
    input --> coverage
    input --> preservation
    output --> preservation

    classDef app fill:#ffdfb8,stroke:#c76b15,color:#482909
    classDef agentNode fill:#d5eaff,stroke:#3377b5,color:#173956
    classDef vectorNode fill:#e9dcff,stroke:#8050c2,color:#402466
    classDef capture fill:#d6f3f2,stroke:#248c91,color:#164e52
    classDef check fill:#dff2db,stroke:#4d9251,color:#234b27
    class app app
    class agent agentNode
    class source,sink vectorNode
    class input,output capture
    class coverage,preservation check
```

- [Workload](workload): three small services instrumented with pinned native tracers
  (ddtrace 4.16.0, dd-trace-js 6.21.0, dd-trace-rs `datadog-opentelemetry` 0.6.0). The client sends six
  checkouts and exits.
- [Agent config](data/agent.yaml): the Agent sends the same payload body to both
  endpoints, so `fakeintake-agent` records exactly what Vector received.
- [Vector config](data/vector.yaml): a `datadog_agent` source feeds a `datadog_traces`
  sink with no transforms.
- Destination: [fakeintake](https://github.com/DataDog/datadog-agent/tree/main/test/fakeintake),
  so no Datadog account or credentials are needed.

## Completion

Compose starts the tracers only after the Agent answers `/info`, and the client only
after the frontend and both downstream services accept connections. When the client
exits, vdev runs the `lifecycle` steps in [test.yaml](config/test.yaml): it stops the
services in order. Each tracer flushes on stop, then the Agent flushes to both
endpoints, then Vector drains its sink. Any unclean exit fails the run, and so does
Vector logging a graceful-shutdown timeout, because it exits 0 in that case. Rust then
reads the still-running fakeintakes, so `vdev e2e test` can be rerun against the same
captures.

## Validations

The [Rust test](../datadog/traces/mod.rs) verifies:

- Input guard: no indexed tracer payloads, which the source would drop.
- Completeness: all six checkout traces contain spans from all three tracers, so a
  tracer that failed to flush fails the run.
- Coverage: the input contains all three tracers and five services, sampling
  priorities 1 and 2, roots, cross-service parents, a trace spread across tracer
  payloads, multi-service chunks, several chunks in one tracer payload, error spans with
  `error.message`, `_dd.p.tid` (128-bit trace IDs), native span links and span events.
- RFC model: flatten each span and its enclosing Agent, tracer and chunk fields into
  a record, keyed by trace ID and span ID. Compare records as a multiset, retaining
  duplicate counts while ignoring grouping and order. Each record is compared field by
  field with the RFC model's output, including RFC 25329 `_dd.p.tid` normalization: a
  span with nonzero high trace ID bits carries the canonical lowercase 16-digit tag,
  including one inherited from a tagged sibling in its chunk. Empty or all-zero tags are
  removed, and spans with an invalid tag or ambiguous siblings are dropped. Each
  differing field is judged by the [rules](#rules) that own it. Missing, extra and
  duplicate records fail.

Results are written to the `datadog_traces_evidence` volume: `summary.md`,
`coverage.json`, `differences.txt` and the decoded `input.txt` and `output.txt`. CI does
not upload that volume, so the test log gets the rules table on success. A failure
prints the first three differences as contextual expected/actual diffs, so changed
fields remain visible without printing an entire record first.

## Rules

[`rules.toml`](../../data/trace-model/rules.toml) lists the RFC rules this test checks,
each linked to its section of the
[Datadog mapping RFC](../../../rfcs/2026-04-29-25329-trace-data-model/datadog-mapping.md).
Each rule names the record fields it governs and whether it's `implemented` yet.

The RFC model in [`rules.rs`](../datadog/traces/rules.rs) always computes the full RFC
output; it never models today's behavior. Each field where Vector's output differs is
then attributed to the rules whose `fields` cover it:

| Difference on a field owned by | Result |
| --- | --- |
| an `implemented` rule | fails: a regression |
| no rule | fails: nobody said this should change |
| only `not-implemented` rules | reported, not failing: the work isn't done yet |

And a `not-implemented` rule whose fields no longer differ on any record fails until
its status is set to `implemented`, so a fix can't regress later.

For example, a span with `targetTPS: 10` and `http.status_code` in both `meta` and
`metrics`, relayed by today's Vector:

| Field | RFC model | Output | Owner | Result |
| --- | --- | --- | --- | --- |
| `payload.target_tps` | 10 | 0 | `DD-TPS-01`, not implemented | reported |
| `span.meta.http.status_code` | removed | `"200"`, kept | `DD-COLLISION-01`, not implemented | reported |
| `span.name` | `"GET"` | `"get"` | no rule | fails |

Most paths are the proto field names under `payload`, `tracer`, `chunk` and `span`. A
`[...]` suffix narrows a path to records where a condition holds: a colliding `meta`
value is `span.meta[kept with span.metrics].<key>` only while it's kept unchanged, so a
wrong value still fails.

Each run prints a result for every rule in the test log and `summary.md`: Holds or
Broken for implemented rules, NotImplemented or NowHolds for the rest, and NotExercised
when no record carries a value on the rule's fields. For example, `rareSamplerEnabled`
and tracer `hostname`, which native tracers here never set.

### When the run fails

- ``<id>` now holds on every record``: your PR implemented that rule. Set its `status`
  to `implemented` in `rules.toml`. That's the whole change: the unit tests don't depend
  on any rule's status, so if anything else in the test has to change, that's a test bug
  for a separate PR.
- `<n> span records differ`: `differences.txt` and the log list each differing field
  with `FAIL` and its owner. Check them against the RFC.
  - A field owned by an implemented rule, or by no rule, changed: a regression, or a
    rule missing from `rules.toml`.
  - Output that follows the RFC but has no rule: add the rule in a separate PR that
    cites the RFC.

| Change to `rules.toml` | Meaning | Review bar |
| --- | --- | --- |
| `not-implemented` to `implemented` | The PR implements it | Normal, the run proves it |
| `implemented` to `not-implemented` | Regression | Explicit justification |
| Add, delete or change a rule's `fields` or `rule` | RFC change | Separate PR, citing the RFC |

A migration PR should only change `status`. Unit fixtures exercise every rule with
non-default values. A field whose rule isn't implemented yet is not checked at all until
it is, even for a wrong value.

## Why this workload

Datadog-specific fields, such as `_dd.p.tid`, sampling tags and tracer metadata, only
come from native tracers, so the input is real tracer traffic rather than OTLP converted
by the Agent. The workload stays small and deterministic because:

- Structural RFC behaviors are covered by this app: distributed traces, chunks with
  several services, errors, links and events, 128-bit IDs and priorities.
- Edge cases are better as fixtures: `meta_struct`, NaN values, invalid IDs. An app
  can't produce these reliably. The Rust tracer does send `http.status_code` in both
  `meta` and `metrics`, which exercises the collision rule.

## Running

```shell
cargo vdev e2e run datadog-traces
```

In CI, a Vector-team member can submit a PR review starting with
`/ci-run-e2e-datadog-traces` to run it against the reviewed commit, or
`/ci-run-e2e-trace-model` to also run the
[multiservice OpenTelemetry test](../opentelemetry-traces-multiservice/README.md).
The merge queue runs it automatically when the paths in
[test.yaml](config/test.yaml) change.

## Limitations

- Target rules cover only the RFC behaviors this workload exercises. Native traffic
  does not guarantee non-default values for every envelope field; synthetic fixtures
  cover those rules.
- Empty envelopes, tracer payloads and chunks have no span record and are not compared.
  Unknown protobuf fields are not retained by the decoder.
- Indexed payloads: Agent 7.84+ sends them by default and Vector drops them, so the
  Agent sets `disable-convert-traces`.
- Native span events come only from Python: Agent 7.84.6 rejects native span events from
  dd-trace-js 6.21.0.
- APM stats are not compared.
- Only direct Python, Node and Rust dependencies are pinned, so transitive versions can
  change between image builds.
