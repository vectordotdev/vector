When a connection drops, the `socket` sink in TCP or Unix stream mode and the
`papertrail` sink now reconnect and retry events whose sends failed.
Delivery remains best effort. A reconnect can produce duplicates, and events
the destination had yet to read when the connection dropped can still be lost.

Send failures are still reported as errors. Events that Vector retries no longer
count toward `component_discarded_events_total` unless they are ultimately dropped.

authors: simdugas
