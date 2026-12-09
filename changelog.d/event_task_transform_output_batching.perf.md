Reduced the CPU cost downstream of event-level task transforms (such as `dedupe`, `throttle`, `reduce`,
`aggregate` and `tag_cardinality_limit`). Their output events are now forwarded in batches instead of one
event per batch, so the next components and buffers handle far fewer batches. Events that are already
available are batched without waiting, and event order is unchanged.

authors: armleth
