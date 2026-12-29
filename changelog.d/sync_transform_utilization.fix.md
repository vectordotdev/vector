The `utilization` metric of synchronous transforms such as `remap` no longer counts output sends that do not block as idle time. With concurrency enabled, it also counts transform work still in flight as busy.

authors: gwenaskell
