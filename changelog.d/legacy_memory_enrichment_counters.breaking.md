# Legacy memory enrichment table counters removed {#legacy-memory-enrichment-counters-removed}

## Summary

The memory enrichment table no longer emits the failure and TTL expiration counters
without the `_total` suffix. These names were [deprecated in 0.59.0](https://vector.dev/deprecations/#memory-enrichment-counter-total-suffix).
The replacement counters retain the same values and tags.

## Migration

Update dashboards and alerts to use the replacement names:

| Removed counter | Replacement |
| --- | --- |
| `memory_enrichment_table_failed_insertions` | `memory_enrichment_table_failed_insertions_total` |
| `memory_enrichment_table_failed_reads` | `memory_enrichment_table_failed_reads_total` |
| `memory_enrichment_table_ttl_expirations` | `memory_enrichment_table_ttl_expirations_total` |

authors: pront
