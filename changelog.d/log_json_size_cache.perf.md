Sources and transforms that add, remove or rename top-level log fields no longer re-compute the event's estimated JSON size for the `component_*_event_bytes_total` metrics, which lowers CPU usage. The reported byte counts stay the same.

authors: armleth
