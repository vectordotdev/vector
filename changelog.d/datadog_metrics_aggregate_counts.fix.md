Add an opt-in `aggregate_counts` setting to the `datadog_metrics` sink to combine
interval-less counters before request batching and avoid colliding COUNT points
across batches. COUNT timestamps use receipt-time seconds when enabled; other
metric types retain their existing behavior.

Merged COUNTs retain the first contribution's `source_type_name` and origin attribution.
If any contribution requests no indexing, the combined COUNT requests no indexing.

Use aggregation only at final Datadog egress.

Within each bucket, mismatched units
reject the conflicting contribution with an error and dropped-event count; its input
batch can be rejected. Empty and missing units are equivalent.

Keep COUNTs and RATEs with different encoded intervals separate during counter collapse,
including when `aggregate_counts` is disabled.

authors: harrisonchin2523
