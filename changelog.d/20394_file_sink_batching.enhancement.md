The `file` sink now batches events per file and writes each batch at once instead of
writing every event separately. This reduces the overhead of writing many events to
a file. Batching is controlled by the new `batch` option:

```yaml
sinks:
  file_out:
    type: file
    path: /data/topics/{{ _topic }}/events.log
    batch:
      max_bytes: 10000000 # default
      timeout_secs: 1 # default
```

Events are now written, and acknowledged, up to `batch.timeout_secs` after the sink
receives them, and only once the write has succeeded. With `compression`, each batch is
written as one complete gzip member or zstd frame: a file can be read while the sink
still has it open, but small batches compress less well. Files stay open for
`batch.timeout_secs` longer than `idle_timeout_secs`.

Issue: https://github.com/vectordotdev/vector/issues/20394

authors: FotoVerite scMarkus
