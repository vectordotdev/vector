---
what: "Ignored metric edits in the `remap` transform"
deprecated_since: "0.64.0"
---

When a `remap` program makes an edit that a metric can't take, Vector ignores that edit and applies the rest.

In a future release, `remap` will validate metric edits when the program finishes. If validation fails, none of the
edits apply. By default, `remap` logs the error and forwards the original metric. With `drop_on_error: true`, it drops
the metric, or sends it to the `dropped` output if `reroute_dropped` is enabled. Logs and traces aren't affected.

A program is affected if it runs on metrics and finishes with a field that metrics don't have, such as `.team`, or a
value that a metric can't hold, such as a string in `.gauge.value`.

If a `remap` transform receives both logs and metrics, use a `route` transform to send the metrics to their own `remap`
transform. For example, replace:

```yaml
transforms:
  enrich:
    type: remap
    inputs: [app]
    source: |
      .tags.env = "prod"
      .team = "payments"
```

with:

```yaml
transforms:
  split:
    type: route
    inputs: [app]
    route:
      metrics:
        type: is_metric

  enrich:
    type: remap
    inputs: [split._unmatched]
    source: |
      .tags.env = "prod"
      .team = "payments"

  enrich_metrics:
    type: remap
    inputs: [split.metrics]
    source: |
      .tags.env = "prod"
```

When migrating:

- `split._unmatched` gets every event that isn't a metric, so `enrich` keeps its program and still handles logs and
  traces.
- Add `enrich_metrics` to the inputs of every component that reads from `enrich`.
- If the two programs share code, put it in a file and list that file first in the `files` option of both transforms,
  followed by a file with each transform's own code.

The same release also changes how `remap` reads and writes metrics:

- Some edits that are ignored today will apply. For example, `. = merge(., {"tags": {"env": "prod"}})` will leave
  only the `env` tag, and `.namespace = null` will remove the namespace.
- With `metric_tag_values: single`, the default, a bare tag such as `flag` will show up in `.tags` as `null` instead
  of being left out. `exists(.tags.flag)` will return `true`, and code that loops over `.tags` will see it. This also
  applies to VRL conditions in `filter` and `route`, which always use `single`.
