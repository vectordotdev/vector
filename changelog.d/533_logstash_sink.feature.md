Added a new `logstash` sink that delivers log events to Logstash Beats inputs, or any other Lumberjack v2 receiver, and marks events as delivered only after the receiver acknowledges them. It supports `tls`, `zlib` compression and the `encoding` options, and sends each event's fields unchanged; use a `remap` transform to add `@timestamp` or `@metadata` where a Logstash pipeline expects them.

authors: lukas-valenta
