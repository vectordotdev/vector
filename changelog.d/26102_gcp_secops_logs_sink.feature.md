Add the `gcp_secops_logs` sink. It sends unstructured logs to Google SecOps with the Chronicle API
`logs:import` method, which replaces the legacy Ingestion API that the `gcp_chronicle_unstructured`
sink uses. It needs `customer_id`, `project_id` and `location`, authenticates with OAuth (a
service account key file or the instance service account), sends namespace and labels with each
log, and splits batches into requests of at most 4,000,000 bytes. Each retry waits at least
1 second. After a 429 response it waits at least 30 seconds, doubling with each consecutive 429
up to 300 seconds by default before jitter; see the sink's retry documentation.

authors: ryboe
