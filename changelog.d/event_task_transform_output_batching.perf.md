Event-level task transforms (`aggregate`, `dedupe`, `delay`, `incremental_to_absolute`, `lua`, `reduce`, `tag_cardinality_limit`, `throttle` and `aws_ec2_metadata`) now forward their output in batches instead of one event per batch, which lowers the CPU cost of the components that follow them.

authors: armleth
