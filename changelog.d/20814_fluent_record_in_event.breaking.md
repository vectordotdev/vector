# `fluent` source record fields are now in the event {#fluent-record-fields}

The `fluent` source now puts the record fields in the event itself when `log_namespace` is enabled, as other sources do. Before, the event was empty and the record was in `%fluent.record`.

## Summary

With `log_namespace: true`, record fields moved from `%fluent.record` to the root of the event. The legacy log namespace is unchanged.

## Migration

In VRL, replace `%fluent.record.<field>` with `.<field>`.

authors: MinhazCodes-R
