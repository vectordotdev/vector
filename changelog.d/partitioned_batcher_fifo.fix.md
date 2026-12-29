Fixed partitioned sink batching reversing the order of two consecutive batches for the same
partition when an event that reaches or exceeds the batch byte limit overflows an open batch.

authors: armleth
