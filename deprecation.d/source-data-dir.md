---
what: "Source-level `data_dir` configuration"
deprecated_since: "0.65.0"
---

The `data_dir` option on the `file`, `journald`, `kubernetes_logs`, and `windows_event_log` sources
is deprecated. Existing overrides still work and emit a warning. Use the
[global `data_dir` option][global-data-dir] for source checkpoints.

There are several ways to migrate. We recommend staging all affected checkpoints first.

Stop Vector and keep the global `data_dir` and source IDs as they are. For each source whose
checkpoint path changes, copy its checkpoints from `<source data_dir>/<source ID>` to a
temporary location outside the directories you plan to change. Once all copies are staged,
move any existing destinations aside and restore each source's checkpoint files directly into
a fresh `<global data_dir>/<source ID>` directory. Remove the overrides, then verify that the
account running Vector can read and write the restored files and write to their directories
before restarting.

[global-data-dir]: https://vector.dev/docs/reference/configuration/global-options/#data_dir
