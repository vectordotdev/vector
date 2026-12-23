The `remap` transform has a new `metric_edit_mode` option. With `metric_edit_mode: atomic`, `remap` checks metric edits when the program ends and applies either all of them or none. The default, `legacy`, keeps the current behavior, which is [deprecated](https://vector.dev/deprecations/#remap-ignored-metric-edits).

authors: JinchengCao
