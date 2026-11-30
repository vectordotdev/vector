`PartitionedBatcher` now checks the timer of each batch every time another batch completes, so a hot key can't keep the batch of a key with few items from ever expiring.

authors: armleth
