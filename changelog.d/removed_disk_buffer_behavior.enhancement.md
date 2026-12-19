Added the `removed_disk_buffer_behavior` global configuration option (`drain_in_background` by default, or `stop`). When set to `stop`, removing a sink with a disk buffer during a configuration reload finishes draining any in-memory buffer stage and in-flight requests, persists acknowledgements, and releases the disk buffer lock instead of leaving the sink draining in the background. Also added an `action` tag (`drain_in_background`, `drain_on_reload`, or `stop`) to `topology_disk_buffer_lifecycle_events_total` for removed disk-buffered sinks.

authors: bruceg
