# Metric edits in `remap` are validated {#remap-metric-edits}

## Summary

The `remap` transform now validates metric edits when the program ends and applies either all of them or none, as
[announced in 0.65.0](https://vector.dev/deprecations/#remap-ignored-metric-edits). An edit that doesn't make a
valid metric, such as `.gauge.value = "abc"`, `.team = "payments"`, or `del(.name)`, fails the program, and `remap`
handles it like other runtime errors. Programs can now change every metric value except a sketch, and change the
type by writing the value of the new type. Logs and traces aren't affected.

## Migration

Edits that `remap` used to ignore now fail the program, and `remap` handles them like other runtime errors. After
upgrading, look for `invalid metric at` in the logs. Each error names the field, such as
`invalid metric at .gauge.value: expected a number or "NaN", got "abc"`.

If a program also handles logs or traces, a field that metrics don't have, such as `.team`, now fails on a metric.
Guard log-only edits with `is_metric()`, or send metrics to their own `remap` with a `route` transform:

#### Old

```coffee
.team = "payments"
```

#### New

```coffee
if !is_metric() { .team = "payments" }
```

Assigning `.` on a metric used to fail, and now applies. The tags in the new object replace the old ones, so to add
or change one tag, assign it directly:

```coffee
.tags.env = "prod"
```

authors: JinchengCao
