Reduced the CPU cost of computing `component_received_event_bytes` and `component_sent_event_bytes` for log events that went through a transform, especially for large nested events.

Transforms running concurrently, such as `remap`, `route` and `filter`, now compute it in parallel instead of in the single task sending their output downstream, which raises their maximum throughput.

authors: gwenaskell
