---
what: "Ignored metric edits in the `remap` transform"
deprecated_since: "0.65.0"
---

When a `remap` program makes an edit that metrics don't support, Vector ignores that edit and applies the rest.
This behavior is deprecated. In v0.67.0 or later, `remap` validates metric edits when the program finishes and applies
either all of them or none. If validation fails, `remap` logs an error and forwards the original metric. Logs and
traces aren't affected.

Before upgrading to v0.67.0, check your `remap` programs for metric edits such as:

- Writes to unsupported fields, such as `.team = "payments"`
- Invalid values, such as `.gauge.value = "abc"`
- Deletions of required fields, such as `del(.name)`

If the transform handles only metrics, remove these edits. If it also handles logs or traces, use `is_metric()`
(available in v0.64.0 and later) to guard the edits that metrics don't support:

```yaml
source: |
  .tags.env = "prod"
  if !is_metric() {
    .team = "payments"
  }
```

Some edits that Vector ignores today will take effect without an error. For example, in v0.67.0 or later, this
assignment will leave `env` as the only tag:

```vrl
. = merge(., {"tags": {"env": "prod"}})
```

To add `env` and keep the other tags, use `.tags.env = "prod"` instead.
