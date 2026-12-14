---
what: "Nested `protocol` configuration for the OpenTelemetry sink"
deprecated_since: "0.64.0"
---

The nested `protocol` block for OTLP/HTTP is deprecated. Existing configs still work with a
warning. See migration example:

```yaml
# Before
protocol:
  type: http
  uri: http://otel-collector:4318/v1/logs
  encoding:
    codec: otlp
---
# After
protocol: http
uri: http://otel-collector:4318/v1/logs
encoding:
  codec: otlp
```
