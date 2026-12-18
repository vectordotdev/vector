---
what: "Ignored metric edits in the `remap` transform"
deprecated_since: "0.65.0"
---

When a `remap` program makes an edit that metrics don't support, Vector ignores that edit and applies the rest.
This behavior is deprecated. In a future version, `remap` will validate metric edits when the program finishes and
apply either all of them or none. If validation fails, `remap` handles it like other runtime errors. Logs and traces
aren't affected.

To prepare, check your `remap` programs for metric edits such as:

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

Also check for edits that Vector ignores today but that will apply without an error, which can change your output.
For example, if this assignment changes the tags that VRL can see, it replaces the whole tag set, leaving `env` as
the only tag:

```vrl
. = merge(., {"tags": {"env": "prod"}})
```

To keep the other tags, use `.tags.env = "prod"` instead.

To switch to the new behavior now, set `metric_edit_mode` to `atomic`:

```yaml
transforms:
  my_remap:
    type: remap
    inputs: ["my_source"]
    metric_edit_mode: atomic
    source: |
      .tags.env = "prod"
```
