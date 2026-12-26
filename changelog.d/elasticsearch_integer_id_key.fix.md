The `elasticsearch` and `opensearch` sinks now accept integers in the field that `id_key` points to. Previously, the integer was silently dropped and the event was sent without a document ID, so a retried event could be stored twice. A warning is now logged once for values that are neither strings nor integers.

authors: GustavFredrikson
