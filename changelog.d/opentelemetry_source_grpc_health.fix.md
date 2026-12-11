The `opentelemetry` source now serves the standard `grpc.health.v1.Health` service on its gRPC
listener, as the `vector` source does. It reports `SERVING` for the whole server (the empty service
name) and for each OTLP service by name: `opentelemetry.proto.collector.logs.v1.LogsService`,
`opentelemetry.proto.collector.metrics.v1.MetricsService` and
`opentelemetry.proto.collector.trace.v1.TraceService`.

Before this change, the OTLP gRPC port did not route health checks. A check got a bare HTTP 404
with no gRPC status. So load balancers and `grpc-health-probe` had to probe an `Export` method
instead. Each such probe also logged a `Grpc error` at the `ERROR` level.

All gRPC sources now leave health checks out of `component_received_bytes_total`, because a probe
carries no events. In the `vector` source, frequent probes previously added a few bytes each to this
metric.

Health checks do not count toward `max_concurrent_requests` and do not use `request_timeout_secs`.
A probe gets an answer even when OTLP exports reach the `max_concurrent_requests` limit.

When a gRPC source shuts down, its health service reports `NOT_SERVING` and then ends each open
`Watch` stream. Before this change, an open stream delayed the shutdown until the shutdown deadline.
It also delayed config reloads by the same amount. This also applies to the `vector` source.

authors: stigglor
