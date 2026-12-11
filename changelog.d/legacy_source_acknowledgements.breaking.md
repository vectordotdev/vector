# Legacy source acknowledgements removed {#legacy-source-acknowledgements-removed}

## Summary

Vector no longer accepts the legacy `acknowledgements` field on sources. The
[source-level setting was deprecated in 0.21.0](https://vector.dev/releases/0.21.0/).
Sources now follow the acknowledgement policy set by their downstream sinks.
The Splunk HEC source retains its indexer acknowledgement object.

## Migration

Remove the source's `acknowledgements` field. On each downstream sink that
should confirm delivery, set:

```yaml
acknowledgements:
  enabled: true
```

Set the global `acknowledgements.enabled` option if the policy should apply
to all sinks. If the old source setting explicitly disabled acknowledgements,
review the connected sinks before removing it. A sink setting applies to all
connected sources, so different policies may require separate sinks.

authors: pront
