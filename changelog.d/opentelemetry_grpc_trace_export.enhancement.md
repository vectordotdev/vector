The `opentelemetry` sink now exports traces over OTLP/gRPC when `protocol: grpc` is set,
in addition to logs and metrics. Spans no longer require an OTLP/HTTP endpoint.

authors: andyqvo
