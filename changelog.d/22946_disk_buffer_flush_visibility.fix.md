Fixed a bug where a single event could get stuck in a `disk` buffer and remain unprocessed until
another event was written to the buffer or Vector was restarted. Fixes #22946.

authors: GobinathAL
