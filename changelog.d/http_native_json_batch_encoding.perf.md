The `http` sink now encodes each `native_json` event once instead of serializing it for batch
sizing and again when building the request. Reuse applies when no field or timestamp
transformations are configured, and batches hold the encoded frames instead of the original
events, so a batch stays within its configured `max_bytes`.

authors: pront
