---
what: "Boolean shorthand for object-valued configuration options"
deprecated_since: "0.60.0"
removed_in: "0.64.0"
---

Vector 0.64.0 removed Boolean shorthand for the object-valued configuration options listed below.
Use the object form to set their `enabled` field.

This applies to `healthcheck` on sinks, global and sink `acknowledgements`, `jetstream` on the NATS sink,
and `acknowledgements` on the Splunk HEC source.
Ordinary boolean options, such as `healthcheck.enabled`, are unaffected.

Please also see the [dedicated note for `use_otlp_decoding`](/deprecations/#opentelemetry-use_otlp_decoding).

### Settings with an `enabled` field

For `healthcheck`, global and sink `acknowledgements`, NATS sink `jetstream`, and Splunk HEC source
`acknowledgements`, replace the boolean with an object containing the same value in `enabled`.
For example, within a sink configuration, replace:

```yaml
healthcheck: false
acknowledgements: true
```

with:

```yaml
healthcheck:
  enabled: false
acknowledgements:
  enabled: true
```

Other options in these objects retain their defaults. Use the same transformation for either `true`
or `false`.
