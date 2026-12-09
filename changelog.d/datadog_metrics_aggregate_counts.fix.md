Add an opt-in `aggregate_counts` setting to the `datadog_metrics` sink to combine
interval-less counters before request batching and avoid colliding COUNT points
across batches. COUNT timestamps use receipt-time seconds when enabled; other
metric types retain their existing behavior.

Keep COUNTs and RATEs with different encoded intervals separate during counter collapse,
including when `aggregate_counts` is disabled.

authors: harrisonchin2523
