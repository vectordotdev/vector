---
what: "Source-level `data_dir` configuration"
deprecated_since: "0.65.0"
---

The `data_dir` option on the `file`, `journald`, `kubernetes_logs`, and `windows_event_log` sources
is deprecated. Existing overrides still work and emit a warning. Use the
[global `data_dir` option][global-data-dir] for source checkpoints.

To migrate, stop Vector and keep the source ID unchanged. If checkpoints need to move from
`<source data_dir>/<source ID>` to `<global data_dir>/<source ID>`, first copy the checkpoints
you want to keep to a temporary directory outside both paths. Move any existing destination
directory aside, then restore the copied files into a fresh destination directory. Remove the
source-level `data_dir`. Before restarting, make sure the account running Vector can read and
write the restored files and write to the destination directory.

[global-data-dir]: https://vector.dev/docs/reference/configuration/global-options/#data_dir
