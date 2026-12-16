---
what: "Ignored metric edits in the `remap` transform"
deprecated_since: "0.65.0"
removed_in: "0.67.0"
---

When a `remap` program made an edit that metrics don't support, Vector ignored that edit and applied the rest.
Vector 0.67.0 removed this behavior. `remap` now validates metric edits when the program finishes and applies either
all of them or none. If validation fails, `remap` handles it like other runtime errors. Logs and traces aren't
affected.

Check your `remap` programs for metric edits such as:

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

Also check for edits that Vector used to ignore but that now apply without an error, which can change your output.
For example, this assignment replaces all existing tags, leaving `env` as the only tag:

```vrl
. = merge(., {"tags": {"env": "prod"}})
```

To keep the other tags, use `.tags.env = "prod"` instead.
