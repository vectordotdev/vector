---
what: "Ignored metric edits in the `remap` transform"
deprecated_since: "0.64.0"
---

When a `remap` program makes an edit that a metric can't take, Vector ignores that edit and applies the rest.
This behavior is deprecated.

In a future release, `remap` will validate metric edits when the program finishes. If validation fails, none of the
edits apply. By default, `remap` logs an error and forwards the original metric. With `drop_on_error: true`, it discards
the metric, or sends it to the `dropped` output if `reroute_dropped: true` is also set. Logs and traces aren't affected.

Check for programs that leave unsupported fields on metrics, such as `.team`, or invalid values, such as `"abc"` in
`.gauge.value`. Remove unsupported fields and fix invalid values in transforms that only handle metrics.

If a `remap` transform handles metrics and other event types, use `is_metric()` to skip the edits that metrics don't
support. For example, replace:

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
  enrich:
    type: remap
    inputs: [app]
    source: |
      .tags.env = "prod"
      if !is_metric() {
        .team = "payments"
      }
```

To keep logs and metrics in separate transforms instead, send metrics to their own `remap` with a `route` transform
that uses `type: is_metric`.

The same release also changes metric tags:

- `. = merge(., {"tags": {"env": "prod"}})`, which is ignored on metrics today, will leave `env` as the only tag.
  To set `env` and keep the other tags, use `.tags.env = "prod"`.
- With `metric_tag_values: single`, the default, bare tags will appear in `.tags` with a `null` value. For a bare
  tag named `flag`, `exists(.tags.flag)` will return `true` instead of `false`. Use `is_string(.tags.flag)` to check
  for a string value. This also applies to VRL conditions in `filter` and `route`, which always use `single`.
