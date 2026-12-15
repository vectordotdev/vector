The `gcp_chronicle_unstructured` sink now retries requests that fail with a transient HTTP status (401, 408, 429, or 5xx other than 501) or a connection error, according to the `request.retry_*` settings. Previously, the events in these requests were dropped after the first attempt.

authors: Mukunth1004
