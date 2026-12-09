Sinks that batch events now emit two new internal metrics:

- `component_sent_batch_events`, a histogram of the number of events in each batch delivered successfully.
- `component_batch_flushes_total`, a counter of released batches tagged with `reason`: `size`, `timeout`, or `shutdown`.

authors: ArunPiduguDD
