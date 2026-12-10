The `remap` transform now adds `%remap.dropped` to metrics that it sends to the `dropped` output. A downstream `remap`
transform can read `%remap.dropped.message` to see why a metric was dropped.

authors: JinchengCao
