Fixed event loss in the `socket` sink (and any sink using the TCP or Unix stream connectors) when
the remote peer reset or timed out the connection. Previously events were marked delivered before
the write was flushed, so a connection teardown mid-send silently dropped the in-flight event.

Events are now collected into a batch that is flushed before being finalized as delivered, and only
the events that actually flushed are marked delivered. If a flush fails, the connection is
re-established and the unflushed events are retried (duplicates are possible on reconnect).
Delivery remains best effort: a successful flush only means the operating system accepted the bytes,
so data the peer had not yet read when it reset the connection can still be lost. The retried unit shrinks after each consecutive failure so a
peer that closes the connection at a fixed record or byte boundary still makes forward progress
instead of resending the same prefix indefinitely. The batch is bounded by both event count and
total encoded size so large records cannot pin an unbounded amount of memory while the remote is
unreachable. Reconnect attempts use exponential backoff with full jitter (capped at 5 seconds), the
socket is opened lazily only when there is data to send, and events still buffered when a sink task
is cancelled or reloaded are marked as errored so acknowledgements reflect undelivered events.

A send failure that is retried is reported as a component error but no longer counted in
`component_discarded_events_total`; events are counted as discarded only if the sink stops before
delivering them. The end of the sink's input does not abandon queued events, but if the topology
detaches the input (for example during a configuration reload that reuses the sink's buffer) while
the sink is connecting or waiting to retry, it stops retrying instead of blocking the reload. TCP peers that shut down only
their write half right after accepting the connection keep receiving events instead of triggering a
reconnect loop.

authors: simdugas
