The `opentelemetry` sink now groups adjacent native logs with matching resource and instrumentation
scope metadata in the same OTLP/HTTP request. This reduces repeated metadata in the payload while
preserving log record order.

authors: pront
