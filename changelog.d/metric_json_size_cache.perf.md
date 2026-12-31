Metric events now cache their estimated JSON size, so the `component_received_event_bytes_total` and `component_sent_event_bytes_total` metrics no longer walk all of a metric's tags at every component. Adding, replacing or removing tags updates the cached size instead of recomputing it. The estimate no longer counts internal event metadata, which is never encoded, so the reported bytes for metric events are slightly lower.

authors: dd-sebastien-lb
