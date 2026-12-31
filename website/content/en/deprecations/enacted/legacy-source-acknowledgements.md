---
what: "Legacy end-to-end `acknowledgements` configuration on sources"
deprecated_since: "0.21.0"
removed_in: "0.64.0"
---

Vector moved end-to-end acknowledgements configuration from sources to sinks in
[0.21.0](https://vector.dev/releases/0.21.0/). Vector 0.64.0 removes the legacy
source option in both its Boolean and object forms.

Remove `acknowledgements` from affected sources. If the old setting was `true`,
enable acknowledgements on the downstream sinks that must confirm delivery.
Use the global `acknowledgements.enabled` setting when the same policy should
apply to all sinks. Review other sources that share a sink before changing the
sink policy. The Splunk HEC source still accepts its indexer acknowledgement
object.

See [End-to-end acknowledgements](https://vector.dev/docs/architecture/end-to-end-acknowledgements/).
