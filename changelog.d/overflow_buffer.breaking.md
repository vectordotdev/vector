# Overflow buffers support only memory to disk {#overflow-buffers}

## Summary

Overflow buffers now use a single `type: overflow` configuration that combines one memory
buffer with one disk buffer. Buffer lists and `when_full: overflow` are no longer accepted.
Standalone memory and disk buffer configurations are unchanged.

Overflow buffers now resume interrupted disk reads when memory delivers an event first.
Previously, an interruption partway through a record could cause Vector to lose its place
and skip buffered events.

## Migration

Replace a memory-to-disk buffer list with an overflow buffer object. Move the first stage's
limit into `memory`, the second stage's `max_size` into `disk`, and the second stage's
`when_full` policy to the outer object:

### Old

```yaml
buffer:
  - type: memory
    max_events: 1000
    when_full: overflow
  - type: disk
    max_size: 1073741824
    when_full: block
```

### New

```yaml
buffer:
  type: overflow
  memory:
    max_events: 1000
  disk:
    max_size: 1073741824
  when_full: block
```

Memory can use `max_size` instead of `max_events`. Keep the same sink ID and `data_dir` to reuse
existing disk data. A one-element buffer list must become a single buffer object.
Memory-to-memory, disk-to-memory, disk-to-disk, and longer chains have no direct replacement;
choose a standalone memory or disk buffer, or the memory-to-disk overflow buffer.

Overflow buffers remain experimental and provide no event ordering guarantees across memory and disk.

authors: robert-blafford_ddog
