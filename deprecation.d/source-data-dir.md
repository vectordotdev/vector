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
2. Keep the source ID the same. Compare the current checkpoint directory,
   `<source data_dir>/<source ID>`, with the destination, `<global data_dir>/<source ID>`.
   In this example, those paths are `/var/lib/app-checkpoints/app_logs` and
   `/var/lib/vector/app_logs`. If both directories contain checkpoints, confirm which set
   Vector should resume from before moving either directory.
3. If you need to move the source's checkpoint directory, first move any existing destination
   directory to a backup location, even if it is empty. Then move the source's directory to
   the destination path. This keeps the checkpoints from ending up in a nested directory.
   Verify that the checkpoint files sit directly inside the destination and that Vector can
   write there.
4. Restart Vector with the updated configuration. Without its existing checkpoints, a source
   may reread or skip logs, depending on its settings.

[global-data-dir]: https://vector.dev/docs/reference/configuration/global-options/#data_dir
