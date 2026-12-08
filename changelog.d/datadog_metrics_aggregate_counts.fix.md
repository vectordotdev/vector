Add an opt-in `aggregate_counts` setting to the `datadog_metrics` sink to combine
interval-less counters before request batching and avoid colliding COUNT points
across batches. COUNT timestamps use receipt-time seconds when enabled; other
metric types retain their existing behavior.

authors: harrisonchin2523
