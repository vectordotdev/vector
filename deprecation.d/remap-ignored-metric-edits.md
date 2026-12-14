---
what: "Ignored metric edits in the `remap` transform"
deprecated_since: "0.65.0"
---

When a `remap` program makes an edit that a metric can't take, Vector ignores that edit and applies the rest.
This behavior is deprecated.

In v0.67.0 or later, `remap` will validate metric edits when the program finishes. If validation fails, none of the
edits apply. By default, `remap` logs an error and forwards the original metric. Logs and traces aren't affected.

Some metric edits that Vector ignores today will apply. For example, `. = merge(., {"tags": {"env": "prod"}})` will
leave `env` as the only tag. To set `env` and keep the other tags, use `.tags.env = "prod"`.

Check for programs that leave unsupported fields on metrics, such as `.team`, assign invalid values, such as
`"abc"` to `.gauge.value`, or delete required fields, such as with `del(.name)`. In transforms that only handle
metrics, remove unsupported writes, fix invalid values, and preserve required fields.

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
