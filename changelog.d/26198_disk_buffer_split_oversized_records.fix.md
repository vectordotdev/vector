Disk buffers no longer drop a whole batch of events when it encodes to more than the maximum record size of 128 MiB, as can happen when a `remap` transform turns one event into many. The batch is now split across several records, and only an event that is too large on its own is dropped.

authors: Y--
