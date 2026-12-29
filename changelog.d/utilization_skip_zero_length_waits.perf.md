Components no longer send utilization updates when their input or output is ready without waiting, which lowers the overhead of the `utilization` metric under load. Synchronous transforms with concurrency enabled now also count work still in flight as busy.

authors: gwenaskell
