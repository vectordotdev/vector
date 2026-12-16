# Metric edits in `remap` are validated {#remap-metric-edits}

## Summary

The `remap` transform now validates metric edits when the program ends and applies either all of them or none, as
[announced in 0.65.0](https://vector.dev/deprecations/#remap-ignored-metric-edits). An edit that doesn't make a
valid metric, such as `.gauge.value = "abc"`, `.team = "payments"`, or `del(.name)`, fails the program, and `remap`
handles it like other runtime errors. Programs can now change every metric value except a sketch, and change the
type by writing the value of the new type. Logs and traces aren't affected.

## Migration

- If a program also handles logs or traces, guard the edits that metrics don't support with `is_metric()`,
  available since v0.64.0, or send metrics to their own `remap` with a `route` transform, which works on every
  version.
- Assigning `.` now applies. `. = merge(., {"tags": {"env": "prod"}})` replaces all tags. To keep the others, use
  `.tags.env = "prod"`. To make sure that `env` is the only tag, use `.tags = {"env": "prod"}`, because assigning
  `.` keeps the tags when the ones that the program reads don't change.
- Until the program ends, reads return what the program wrote. `.gauge.value = 100` reads back `100`, not `100.0`,
  and after `.type = "counter"`, the value is still in `.gauge`, such as in
  `.counter.value = float!(.gauge.value) * 2`.
- With `metric_tag_values` set to `auto` or `full`, an index into a tag that reads as an array, such as
  `.tags.env[0]`, returns that value instead of `null`, as `get!(.tags.env, [0])` already does.
- Before arithmetic on a value that can be NaN, check `.gauge.value != "NaN"`, because NaN reads as the string
  `"NaN"` and a write that isn't a number now fails the program.

authors: JinchengCao
