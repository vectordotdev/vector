Fixed a configuration reload failing when it adds back a sink with a disk buffer that was removed by
an earlier reload while that sink was still draining its buffer in the background. The reload now
stops the old sink first: it waits for acknowledgements of events the old sink already sent, saves
them in the buffer, and then starts the new sink on the same buffer, so it resumes where the old
sink left off. This wait is bounded by the graceful shutdown limit (`--graceful-shutdown-limit-secs`).
If the old sink does not stop in time, it is stopped forcefully and its unacknowledged events are
sent again by the new sink. With `--no-graceful-shutdown-limit`, the reload waits for the old sink
without a time limit. A failed reload that removed such a sink now also stops it before rolling
back, so the restored sink resumes from its buffer instead of the restore failing and Vector
shutting down. If a write to such a buffer was waiting for free space when its sink was removed,
it now gives up once the old sink stops instead of keeping the buffer locked until Vector restarts.
Its events are dropped, reported in `buffer_discarded_events_total` and as errored to sources
that wait for acknowledgements, so those sources can send them again. This applies only to buffers
whose stages are all disk buffers. Buffers with a memory stage, and other reloads, are not
affected.

authors: bruceg
