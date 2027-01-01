The `opentelemetry` source now rejects requests whose resource and scope attributes, copied into each log record, span, or metric data point, would exceed the maximum decompressed request size. These requests return HTTP 413 or gRPC `RESOURCE_EXHAUSTED`.

authors: taylorchandleryoung
