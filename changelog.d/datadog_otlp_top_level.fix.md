The `datadog_traces` sink now derives missing top-level markers for OTLP traces when the
`typed-trace` feature is enabled, allowing service-entry spans to contribute APM stats.

authors: tessneau
