Fixed a configuration reload failing when it adds back a sink with a disk buffer that was removed by
an earlier reload while that sink was still draining its buffer in the background. The reload now
stops the old sink first: it waits for acknowledgements of events the old sink already sent, saves
them in the buffer, and then starts the new sink on the same buffer, so it resumes where the old
sink left off. This wait is bounded by the graceful shutdown limit (`--graceful-shutdown-limit-secs`).
If the old sink does not stop in time, it is stopped forcefully and its unacknowledged events are
sent again by the new sink. With `--no-graceful-shutdown-limit`, the reload waits for the old sink
without a time limit. A failed reload that removed such a sink now also stops it before rolling
back, so the restored sink resumes from its buffer instead of the restore failing and Vector
shutting down. During Vector shutdown, background-draining sinks now participate in the graceful
shutdown wait. If a sink finishes before the limit, the buffer is closed and its acknowledged
progress is persisted; if the limit expires, the sink is stopped and unfinished events remain
available for redelivery. With `--no-graceful-shutdown-limit`, shutdown waits for them without a
time limit. This applies only to buffers whose stages are all disk buffers. Buffers with a memory
stage, and other reloads, are not affected.

authors: bruceg
