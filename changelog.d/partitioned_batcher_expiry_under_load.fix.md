`PartitionedBatcher` now checks the timer of each batch every time another batch completes, not only when the input pauses. Before, while a hot key kept the input busy, the batch of a key with few items next to it never expired.

authors: armleth
