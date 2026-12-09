# Boolean shorthand for object settings removed {#boolean-configuration-shorthand-removed}

## Summary

The [Boolean shorthand deprecated in 0.60.0](https://vector.dev/deprecations/#boolean-configuration-shorthand)
no longer loads for sink `healthcheck`, global and sink `acknowledgements`,
NATS sink `jetstream`, and Splunk HEC source `acknowledgements`.

## Migration

Replace each bare Boolean with an object that sets `enabled` to the same value.
For example, migrate a sink configuration from:

```yaml
healthcheck: false
acknowledgements: true
```

To:

```yaml
healthcheck:
  enabled: false
acknowledgements:
  enabled: true
```

Use the same form for values supplied by environment variables or secrets.
Put the placeholder inside the `enabled` field.

authors: pront
