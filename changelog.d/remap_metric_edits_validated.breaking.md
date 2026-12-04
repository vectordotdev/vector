# `remap` applies metric edits together and rejects invalid ones {#remap-metric-edits-validated}

## Summary

The `remap` transform now applies the edits that a VRL program makes to a metric event together, when the
program finishes, and only if the result is a valid metric.

Previously, an edit that the metric rejected, such as a string assigned to `.gauge.value` or `del(.name)`,
was ignored without an error, while the program's other edits applied. Now the program can make any edit
while it runs, and it reads back what it wrote. When the program finishes, the fields that it changed are
checked against the metric data model. If they're valid, all the edits apply. If not, none of them apply,
including tag and `%` metadata edits, and the event is handled like any other runtime error: by default
it's forwarded unchanged, or it's dropped or rerouted with `drop_on_error` and `reroute_dropped`.

Fields that aren't part of a metric, such as one that a program shared with logs sets, are dropped from
the output instead of causing an error. Writing tags back unchanged, as in `.tags = .tags`, now keeps
every value of a multi-value tag.

## Migration

Programs whose metric edits were silently ignored now fail. After upgrading, check the `remap` error logs
and the `component_errors_total` metric, and fix the edits that they report. For example:

- Assign tag values as strings, such as `.tags.code = to_string(.status)`, not integers.
- Only change `.type` between `counter` and `gauge`, and only on counters and gauges.
- Don't delete required fields, such as `.name`, `.kind`, `.type`, or the value.
- Don't write the value of a set, aggregated histogram, aggregated summary, or sketch, or the `statistic`
  of a distribution.
- Fix typos inside value fields, such as `.gauge.vaue`.
- Use `del()` to remove an optional field, such as `.namespace`, instead of setting it to `null`.

With `drop_on_error: true`, a metric whose edits are invalid is now dropped, instead of passing through with
only some of its edits.

With `reroute_dropped: true`, `remap` doesn't log these errors or count them in `component_errors_total`.
If `drop_on_error` is also enabled, the metric goes to the `dropped` output with a `metadata.dropped.reason`
tag, but without the error message. Otherwise, the original metric passes through the main output, with no
sign of the error.

A program now reads back the value that it assigned. After `.gauge.value = 100`, `.gauge.value` is `100`
rather than `100.0`, although the metric still stores a float.

authors: JinchengCao
