# Legacy `aggregate_failed_updates` counter removed {#legacy-aggregate-failed-updates-counter-removed}

## Summary

The `aggregate` transform no longer emits the `aggregate_failed_updates` counter.
It was [deprecated in 0.59.0](https://vector.dev/deprecations/#aggregate-failed-updates-total-suffix)
in favor of `aggregate_failed_updates_total`, which reports the same value with the same tags.

## Migration

Update dashboards and alerts that reference `aggregate_failed_updates` to use `aggregate_failed_updates_total`.

authors: pront
