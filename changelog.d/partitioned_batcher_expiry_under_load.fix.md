`PartitionedBatcher` now flushes a partition's batch once it times out even while the input stays busy. Before, while a hot key kept the input ready, the batch of a key with few items next to it never expired: it left only once it filled up or the input paused.

authors: armleth
