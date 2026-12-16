The `aggregate` transform now registers its `aggregate_events_recorded_total` and `aggregate_failed_updates_total` counters once at startup instead of on every event, which lowers its CPU cost per metric. Metric names and tags are unchanged. Both counters are now reported from startup with a value of 0, instead of appearing only after the first recorded event or failed update.

authors: armleth
