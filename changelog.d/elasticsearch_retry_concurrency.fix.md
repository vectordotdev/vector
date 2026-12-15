With fixed `request.concurrency`, the `elasticsearch` sink now limits unfinished bulk batches to the combined capacity of its configured endpoints. Batches waiting to retry count toward this limit regardless of their size in bytes. This restores backpressure during failures while preserving per-endpoint concurrency. Adaptive concurrency is unchanged.

authors: Volevanius
