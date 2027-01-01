Constrained the `aws_s3` source's `sqs.poll_secs` and the `aws_sqs` source's `poll_secs` configuration fields to the AWS-imposed maximum of 20 seconds. These fields map to SQS `ReceiveMessage`'s `WaitTimeSeconds` parameter. Values above 20 caused AWS to reject the call, manifesting as silent ingestion failure. Vector now fails validation if the value is set above 20.

authors: st-omarkhalid
