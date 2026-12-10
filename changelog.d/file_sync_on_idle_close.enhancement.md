The `file` sink now supports `sync_on_idle_close: false` to let the filesystem
write back idle files.

The sink still finalizes compressed output before closing.

By default, the sink continues to synchronize idle files.

authors: d4nuu8
