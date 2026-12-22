---
what: "Source-level `data_dir` configuration"
deprecated_since: "0.65.0"
---

The `data_dir` option on the `file`, `journald`, `kubernetes_logs`, and `windows_event_log` sources
is deprecated. Vector warns when a source uses this option and continues to honor the override
during the migration window. Use the [global `data_dir` option][global-data-dir] for source
checkpoints.

For example, if your configuration contains:

```yaml
data_dir: /var/lib/vector
sources:
  app_logs:
    type: file
    include: ["/var/log/app/*.log"]
    data_dir: /var/lib/app-checkpoints
```

Remove the override:

```yaml
data_dir: /var/lib/vector
sources:
  app_logs:
    type: file
    include: ["/var/log/app/*.log"]
```

Before restarting Vector with the new configuration:

1. Stop Vector so it can flush its checkpoints before you move them.
2. Keep the source ID the same. If the checkpoint directory changes, move the source's directory
   from `<source data_dir>/<source ID>` to `<global data_dir>/<source ID>`. In the example, move
   `/var/lib/app-checkpoints/app_logs` to `/var/lib/vector/app_logs`. Check for existing state at
   the destination before moving anything and ensure Vector can write to the destination.
3. Restart Vector with the updated configuration. Without its existing checkpoints, a source
   may reread or skip logs, depending on its settings.

[global-data-dir]: https://vector.dev/docs/reference/configuration/global-options/#data_dir
