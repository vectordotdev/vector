# `fluent` source record fields are now in the event {#fluent-record-fields}

## Summary

With `log_namespace: true`, the `fluent` source now puts the record fields at the root of the event, as other sources do. Before, the event was empty and the record was in `%fluent.record`. The legacy log namespace is unchanged.

## Migration

In VRL, replace `%fluent.record.<field>` with `.<field>`.

If a `remap` transform used `. = encode_json(%fluent.record)` to send the whole record to a sink with the `text` codec, also assign the `message` meaning to the encoded string. Otherwise the sink writes empty messages.

```coffee
. = encode_json(.)
set_semantic_meaning(., "message")
```

authors: MinhazCodes-R
