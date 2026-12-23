Fixed a memory leak when `--allocation-tracing` is enabled: per-thread allocation statistics (about 4 KiB per thread) were never released when a thread exited, so memory grew steadily as Tokio's blocking pool spawned and retired threads. Storage released by exited threads is now reused by new threads.

authors: osakatakoyakinandeyanen
