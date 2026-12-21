Add an opt-in `aggregate_counts` setting for a dedicated input of untimestamped,
incremental, interval-less COUNTs at final Datadog egress. Combine contributions
before request batching using receipt-time seconds and standard intake tag normalization.
Unsupported metric types and timestamped COUNTs are rejected with an error and dropped-event
count; their input batch can be permanently rejected. Keep other traffic on a separate sink.

Pending COUNT state is bounded and backpressures at the configured limits. A backwards clock
correction holds emission until UTC catches up, including during graceful shutdown. Shared
upstream sources can propagate backpressure between routes; strict isolation needs separate ingress.

Merged COUNTs retain the first `source_type_name`, origin attribution, and unit. Accepted
no-index requests apply to the entire sum. Mismatched units reject the conflicting contribution;
empty and missing units are equivalent.

Keep COUNTs and RATEs with different encoded intervals separate during counter collapse,
including when `aggregate_counts` is disabled. Preserve interval-bearing gauge ordering.

authors: harrisonchin2523
