The `remap` transform has a new `metric_edit_mode` option. With `metric_edit_mode: atomic`, `remap` validates metric
edits when the program ends and applies either all of them or none. An edit that doesn't make a valid metric, such as
`.gauge.value = "abc"`, `.team = "payments"`, or `del(.name)`, fails the program, and `remap` handles it like other
runtime errors. Programs can also change every metric value except a sketch, and change the type by writing the value
of the new type. The default, `legacy`, keeps the current behavior, which is
[deprecated](https://vector.dev/deprecations/#remap-ignored-metric-edits).

authors: JinchengCao
