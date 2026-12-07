The `aws_sqs` source supports opt-in `auto_visibility_renewal` while waiting for end-to-end acknowledgements. Renewal covers downstream backpressure and retries, requires `sqs:ChangeMessageVisibility`, and stops when the batch is finalized or SQS's 12-hour receipt limit is reached. Use a memory sink buffer to acknowledge destination delivery rather than disk acceptance. Destinations must still tolerate duplicates.

authors: luiseterc
