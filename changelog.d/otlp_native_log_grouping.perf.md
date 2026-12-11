The `opentelemetry` sink now groups adjacent native logs in OTLP/HTTP protobuf and OTLP/gRPC
requests when their resource and instrumentation scope metadata match. This reduces repeated
metadata in the payload and preserves log record order.

authors: pront
