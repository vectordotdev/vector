The `aws_s3` and `aws_sqs` sources now log transient failures to fetch SQS messages, such as a dropped connection, a timeout, or a server error, as warnings instead of errors, and no longer count them in `component_errors_total`, because the next poll retries them. Other failures, such as a missing queue or denied access, are still reported as errors.

authors: jackie8c
