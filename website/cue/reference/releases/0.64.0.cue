package metadata

releases: "0.64.0": {
	date: "2026-12-14"

	description: #"""
		The [COSE team](https://opensource.datadoghq.com/about/#the-community-open-source-engineering-team) is happy to announce Vector `0.64.0`! 🚀

		Thanks to the 23 contributors who made the 36 changes in this release:

		- [5 breaking changes](/releases/0.64.0/#breaking-changes)
		- [3 new features](/releases/0.64.0/#new-features)
		- [5 enhancements](/releases/0.64.0/#enhancements)
		- [5 performance improvements](/releases/0.64.0/#performance-improvements)
		- [18 bug fixes](/releases/0.64.0/#bug-fixes)

		Upgrading to 0.64? Read the [upgrade guide](/releases/0.64.0/#upgrade-guide).
		"""#

	changelog: [
		{
			type: "fix"
			description: #"""
				The `kubernetes_logs` source now annotates logs from init containers, sidecar containers (init containers with `restartPolicy: Always`) included, with `container_id`, `container_image` and `container_image_id`, as it already did for regular containers.
				"""#
			pr_numbers:   [26797]
			contributors: ["astorath"]
		},
		{
			type: "fix"
			description: #"""
				Fixed the `kafka` source silently stopping consumption of a partition that was re-assigned to it during a consumer group rebalance, which caused consumer lag to build up until the process was restarted. This could happen when pending acknowledgements could not be drained within `drain_timeout_ms`, for example under sink backpressure. In that situation the source now waits for the stopped partition consumers to fully end before the rebalance or shutdown continues, which can take slightly longer than `drain_timeout_ms`.
				"""#
			pr_numbers:   [26438]
			contributors: ["sandervandegeijn"]
		},
		{
			type: "enhancement"
			description: #"""
				Add the ability to set the log group class for the `aws_cloudwatch_logs` sink when creating the log group. Optional field that defaults to `standard` when omitted.  The log class can only be set during group creation and cannot be changed after.
				"""#
			pr_numbers:   [24328]
			contributors: ["cahartma"]
		},
		{
			type: "fix"
			description: #"""
				When a connection drops, the `socket` sink in TCP or Unix stream mode and the
				`papertrail` sink now reconnect and retry events whose sends failed.
				Delivery remains best effort. A reconnect can produce duplicates, and events
				the destination had yet to read when the connection dropped can still be lost.
				
				Send failures are still reported as errors. Events that Vector retries no longer
				count toward `component_discarded_events_total` unless they are ultimately dropped.
				"""#
			pr_numbers:   [25132]
			contributors: ["simdugas"]
		},
		{
			type: "fix"
			description: #"""
				Fix disk-buffer shutdown waiting for partial sink batches to reach their timeout. Sinks such as
				`aws_s3` now flush partial batches when buffered input ends and complete acknowledgement checkpointing
				before the sink finishes shutting down. Fixes #25774.
				"""#
			pr_numbers:   [27260]
			contributors: ["garryliu-stripe"]
		},
		{
			type: "fix"
			description: #"""
				Sinks that encode a batch of events now report every event discarded when one event fails to encode. Previously only the failing event was counted, so the remaining events in the batch were lost from both `component_sent_events_total` and `component_discarded_events_total`.
				"""#
			pr_numbers:   [27328]
			contributors: ["Goldloli"]
		},
		{
			type: "fix"
			description: #"""
				Fixed a bug in the `file` source where a 1-byte short read during gzip header detection could misclassify a valid gzip file as plain text.
				"""#
			pr_numbers:   [27314]
			contributors: ["lukesteensen"]
		},
		{
			type: "fix"
			description: #"""
				File-backed enrichment tables now reload when the data file's modification time changes in either direction.
				Previously a file rewritten with an older modification time, for example after the system clock was stepped backwards, was never reloaded and stale data kept being served.
				"""#
			pr_numbers:   [27400]
			contributors: ["hz2"]
		},
		{
			type: "enhancement"
			description: #"""
				Custom `headers` can now also be defined on `websocket` source, to be added to the connection request.
				"""#
			pr_numbers:   [27440]
			contributors: ["esensar", "Quad9DNS"]
		},
		{
			type: "fix"
			description: #"""
				The `amqp` sink now bounds pending publish requests using `max_channels`, preventing
				unbounded request accumulation when channels or publisher confirmations are unavailable.
				Each sink has its own limit.
				"""#
			pr_numbers:   [26727]
			contributors: ["mojish"]
		},
		{
			type: "enhancement"
			description: #"""
				The Azure Blob sink now supports the `api_version` option to override the `x-ms-version` request
				header for Azure Stack Hub and other compatible storage services. When unset, Shared Key
				authentication continues to use `2025-11-05`, and other authentication methods retain the Azure
				SDK default.
				"""#
			pr_numbers:   [26342]
			contributors: ["opencow"]
		},
		{
			type:     "chore"
			breaking: true
			title:    "Boolean shorthand for object settings removed"
			anchor:   "boolean-configuration-shorthand-removed"
			description: #"""
				The [Boolean shorthand deprecated in 0.60.0](https://vector.dev/deprecations/#boolean-configuration-shorthand)
				no longer loads for sink `healthcheck`, global and sink `acknowledgements`,
				NATS sink `jetstream`, and Splunk HEC source `acknowledgements`.
				"""#
			pr_numbers:   [27448]
			contributors: ["pront"]
		},
		{
			type: "perf"
			description: #"""
				The `datadog_search` condition now evaluates some attribute and tag wildcard patterns faster, including `*foo` and `*foo*`. Match results stay the same.
				"""#
			pr_numbers:   [27416]
			contributors: ["armleth"]
		},
		{
			type: "fix"
			description: #"""
				Fix a disk buffer (`type: disk`) reader occasionally stalling on a record that had just been
				written. The writer woke the reader before the record was fully written to the data file, so the
				reader found an incomplete record and waited until the next write or until the buffer closed.
				Records are now read as soon as they are written. Each disk buffer flush now waits for its write to
				finish, which adds a small amount of latency per write.
				"""#
			pr_numbers:   [27436]
			contributors: ["bruceg"]
		},
		{
			type: "perf"
			description: #"""
				Reduced the CPU cost of computing `component_received_event_bytes` and `component_sent_event_bytes` for log events that went through a transform, especially for large nested events.
				"""#
			pr_numbers:   [27480]
			contributors: ["gwenaskell"]
		},
		{
			type: "enhancement"
			description: #"""
				The GELF decoder's `relaxed` validation mode now accepts the spec'd numeric fields (`level`,
				`line`, and `timestamp`) sent as JSON strings holding numeric values (e.g. `"level": "6"`)
				and coerces them to numbers, matching the lenient decoding of the Graylog server. It also no
				longer rejects duplicate JSON keys, keeping the last value. Strict validation mode is unchanged
				and still rejects such messages.
				"""#
			pr_numbers:   [27268]
			contributors: ["yackushevas"]
		},
		{
			type: "fix"
			description: #"""
				The `vector` and `opentelemetry` sources now close connections that reach `keepalive.max_connection_age_secs` gracefully, with an HTTP/2 GOAWAY frame.
				In-flight requests finish and clients open a new connection for later requests.
				Previously the server stopped reading from the connection, so requests in flight or sent at that moment failed, and OTLP exporters that do not retry dropped data.
				`max_connection_age_grace_secs` now sets how long in-flight requests may continue after the GOAWAY before the server closes the connection.
				It defaults to 30 seconds, so every connection is closed by age + grace at the latest, including clients that stop responding or never complete their TLS or HTTP/2 handshake.
				"""#
			pr_numbers:   [27404]
			contributors: ["nicholasklem"]
		},
		{
			type: "fix"
			description: #"""
				Fixed transforms holding on to a sink's buffer after a configuration reload removed or changed that
				sink. A transform previously released the sink only when it sent its next events to that output, so
				a sink behind an idle transform, or behind a rarely used named output such as a `route` branch, kept
				its disk buffer locked. A later reload that opened the same disk buffer could then fail. Transforms
				now release removed and changed sinks as soon as the reload happens, even while another output of the
				same transform is blocked by backpressure.
				"""#
			pr_numbers:   [27435]
			contributors: ["bruceg"]
		},
		{
			type: "fix"
			description: #"""
				Fixed a memory leak in internal metrics expiration. Expired metrics were removed from the registry but their keys were kept in a timeout cache forever, so memory grew with every unique set of labels seen. This mostly affected `kubernetes_logs`, where each new pod creates new `pod_name` labeled metrics.
				"""#
			pr_numbers:   [26907]
			contributors: ["vinzee"]
		},
		{
			type: "perf"
			description: #"""
				The `json` decoding codec now parses input directly into Vector's internal value type instead of
				building an intermediate `serde_json::Value` first, reducing JSON decoding time by roughly 40% in
				benchmarks.
				"""#
			pr_numbers:   [27475]
			contributors: ["Yubinghan1"]
		},
		{
			type:     "chore"
			breaking: true
			title:    "Legacy `aggregate_failed_updates` counter removed"
			anchor:   "legacy-aggregate-failed-updates-counter-removed"
			description: #"""
				The `aggregate` transform no longer emits the `aggregate_failed_updates` counter.
				It was [deprecated in 0.59.0](https://vector.dev/deprecations/#aggregate-failed-updates-total-suffix)
				in favor of `aggregate_failed_updates_total`, which reports the same value with the same tags.
				"""#
			pr_numbers:   [27412]
			contributors: ["pront"]
		},
		{
			type:     "chore"
			breaking: true
			title:    "Legacy memory enrichment table counters removed"
			anchor:   "legacy-memory-enrichment-counters-removed"
			description: #"""
				The memory enrichment table no longer emits the failure and TTL expiration counters
				without the `_total` suffix. These names were [deprecated in 0.59.0](https://vector.dev/deprecations/#memory-enrichment-counter-total-suffix).
				The replacement counters retain the same values and tags.
				"""#
			pr_numbers:   [27414]
			contributors: ["pront"]
		},
		{
			type:     "chore"
			breaking: true
			title:    "Legacy source acknowledgements removed"
			anchor:   "legacy-source-acknowledgements-removed"
			description: #"""
				Vector no longer accepts the legacy `acknowledgements` field on sources. The
				[source-level setting was deprecated in 0.21.0](https://vector.dev/releases/0.21.0/).
				Sources now follow the acknowledgement policy set by their downstream sinks.
				The Splunk HEC source retains its indexer acknowledgement object.
				"""#
			pr_numbers:   [27448]
			contributors: ["pront"]
		},
		{
			type: "feat"
			description: #"""
				Added gRPC transport support for the `opentelemetry` sink, including TLS and gzip or zstd
				compression for requests and responses. Set `protocol: grpc` and `uri` to your OTLP/gRPC
				endpoint, such as `http://localhost:4317`. Vector converts native logs and metrics to OTLP
				for export over gRPC. Use OTLP/HTTP for traces.
				"""#
			pr_numbers:   [24972]
			contributors: ["thomasqueirozb", "sakateka", "pront"]
		},
		{
			type: "feat"
			description: #"""
				The `otlp` codec now converts native Vector log events to OTLP log records, so logs from any source can
				be sent with the `opentelemetry` sink without a `remap` transform that builds the `resourceLogs` structure.
				For example, this log event from the `file` source:
				
				```yaml
				message: disk full
				host: web-1
				timestamp: 2026-10-09T12:00:00Z
				source_type: file
				```
				
				is sent as this OTLP log record (shown as YAML, without default fields):
				
				```yaml
				resourceLogs:
				  - scopeLogs:
				      - logRecords:
				          - timeUnixNano: "1791547200000000000"
				            body:
				              stringValue: disk full
				            attributes:
				              - key: host
				                value:
				                  stringValue: web-1
				```
				
				The conversion is the inverse of the `opentelemetry` source decoding. A log event with a `resourceLogs`,
				`resourceMetrics`, or `resourceSpans` root field is treated as an OTLP request that is already built,
				and is sent as it is.
				
				The source type marker identifies the Vector source component type that produced the event, for example
				`source_type: file`.
				
				With `log_namespace: false` (Legacy namespace), fields with no OTLP equivalent are sent as log record
				attributes. A timestamp inside the configured message field still sets `timeUnixNano` and remains in
				the body. The marker's location is configured with `log_schema.source_type_key` (default:
				`.source_type`). The codec omits this internal field. If the configured path points to metadata and
				that field exists (for example, `%source_type`), the matching payload field (`.source_type`) is kept as
				an attribute. Otherwise, the matching event field is omitted, because some Legacy sources still write
				the marker there.
				
				With `log_namespace: true` (Vector namespace), the entire event payload becomes the OTLP `body`.
				A payload field named `.source_type` is preserved in the body, not sent as an attribute. The internal
				marker is stored separately in `%vector.source_type` metadata and is not sent.
				"""#
			pr_numbers:   [26605]
			contributors: ["thomasqueirozb"]
		},
		{
			type: "perf"
			description: #"""
				The `opentelemetry` sink now groups adjacent native logs in OTLP/HTTP protobuf and OTLP/gRPC
				requests when their resource and instrumentation scope metadata match. This reduces repeated
				metadata in the payload and preserves log record order.
				"""#
			pr_numbers:   [27516]
			contributors: ["pront"]
		},
		{
			type:     "chore"
			breaking: true
			title:    "APT and YUM package signing key change"
			anchor:   "apt-yum-signing-key-change"
			description: #"""
				Vector's APT and YUM repositories use a new signing key. Existing clients that
				trust only the Datadog signing keys must add the new key to continue installing
				and updating packages.
				"""#
			pr_numbers:   [27368]
			contributors: ["pront"]
		},
		{
			type: "enhancement"
			description: #"""
				Iterating over all fields of a log event, as the `reduce` transform does for every event, no longer runs a regex on each field name to decide whether it needs quotes. This lowers CPU usage and removes regex cache-pool contention when several threads iterate fields at once.
				"""#
			pr_numbers:   [27331]
			contributors: ["gwenaskell"]
		},
		{
			type: "fix"
			description: #"""
				The `reduce` transform no longer merges a field twice when its `merge_strategies` key is a quoted path such as `'"a-b"'`. These fields were also merged by the default strategy, so a `sum` over 1 and 2 gave 6 instead of 3, and an `array` strategy contained every value twice.
				"""#
			pr_numbers:   [27442]
			contributors: ["armleth"]
		},
		{
			type: "fix"
			description: #"""
				The `remap` transform no longer panics when a VRL program makes a metric edit that the metric rejects, such as assigning a string to `.gauge.value`, and a later expression then fails because it expects the assigned type. The event is now handled like any other runtime error: by default the original event is forwarded, and `drop_on_error` and `reroute_dropped` apply as usual.
				"""#
			pr_numbers:   [27434]
			contributors: ["JinchengCao"]
		},
		{
			type: "fix"
			description: #"""
				The `remap` transform no longer panics when it can't forward the original event after a VRL runtime error. It now drops that event, logs an error, and keeps processing later events.
				"""#
			pr_numbers:   [27449]
			contributors: ["JinchengCao"]
		},
		{
			type: "fix"
			description: #"""
				The `remap` transform now logs runtime errors and counts them in `component_errors_total` unless the event goes to the `dropped` output:
				
				| `drop_on_error` / `reroute_dropped` | Routing and error reporting |
				| --- | --- |
				| `false` / `false` | Default output. Errors are still logged and counted. |
				| `false` / `true` | Default output. Errors are now logged and counted. |
				| `true` / `false` | Discarded. Errors are still logged and counted. |
				| `true` / `true` | `dropped` output. Errors are still not logged or counted. |
				"""#
			pr_numbers:   [27506]
			contributors: ["JinchengCao"]
		},
		{
			type: "perf"
			description: #"""
				TLS clients now share one copy of the system CA certificates instead of each loading their own. Every HTTP-based sink and every TLS connection of a socket sink previously kept its own copy, about 1.4 MB of memory each, and each HTTP client builds several of them. Which certificates are trusted does not change, but the system CA certificates are now read once per process: a change to the system bundle applies after a restart rather than on configuration reload.
				"""#
			pr_numbers:   [27443]
			contributors: ["armleth"]
		},
		{
			type: "fix"
			description: #"""
				TCP source shutdown warnings and fatal framing error logs now include the remote `peer_addr`.
				The UDP socket source reports the sender as `peer_addr` in truncation warnings and in codec logs
				collected through `internal_logs`.
				"""#
			pr_numbers:   [27386]
			contributors: ["pront"]
		},
		{
			type: "fix"
			description: #"""
				Enable TLS 1.3 on Vector's shared TLS listeners, including the `opentelemetry` and
				`vector` sources. Existing TLS protocol and cipher settings remain available, and
				no configuration changes are required.
				"""#
			pr_numbers:   [27466]
			contributors: ["pront"]
		},
		{
			type: "feat"
			description: #"""
				Added `event_type()`, `is_log()`, `is_metric()`, and `is_trace()` so a VRL program can tell whether its input is a
				log, metric, or trace.
				"""#
			pr_numbers:   [27521]
			contributors: ["JinchengCao"]
		},
	]

	vrl_changelog: "### [0.41.0 (2026-12-14)](https://github.com/vectordotdev/vrl/releases/tag/v0.41.0)\n\n#### New Features\n\n- Added a `parse_ddtags` function that parses Datadog tag strings (comma-separated `key:value` pairs) into objects. The `multivalue` parameter controls duplicate key handling.\n\n  *Thanks to [Mk555](https://github.com/Mk555) for contributing PR [#2084](https://github.com/vectordotdev/vrl/pull/2084)!*\n- Added `Value::estimated_json_encoded_size`. Objects cache their size, so re-estimating after a small change only walks the objects that changed.\n\n  *Thanks to [gwenaskell](https://github.com/gwenaskell) for contributing PR [#2111](https://github.com/vectordotdev/vrl/pull/2111)!*\n\n#### Enhancements\n\n- `parse_timestamp` now accepts an array of formats in `format` and returns the result of the first one that matches.\n\n  *Thanks to [sainad2222](https://github.com/sainad2222) for contributing PR [#2036](https://github.com/vectordotdev/vrl/pull/2036)!*\n\n#### Performance Improvements\n\n- Formatting a path field no longer runs a regex to decide whether the field needs quotes. This removes regex cache-pool contention when paths are formatted from many threads at once.\n\n  *Thanks to [gwenaskell](https://github.com/gwenaskell) for contributing PRs [#2097](https://github.com/vectordotdev/vrl/pull/2097), [#2085](https://github.com/vectordotdev/vrl/pull/2085)!*\n- Improved `Value::Timestamp` RFC 3339 rendering performance across serialization, formatting, and string conversion.\n\n  *Thanks to [thomasqueirozb](https://github.com/thomasqueirozb) for contributing PR [#2091](https://github.com/vectordotdev/vrl/pull/2091)!*\n- Optimized the `unnest` stdlib function to avoid redundant full-root clones on error, empty-array, root-path, and owned-target paths, reuse the base object for the final element, and overwrite pure-field paths in place instead of pruning and reinserting on each output element.\n\n  *Thanks to [jimmystewpot](https://github.com/jimmystewpot) for contributing PR [#2076](https://github.com/vectordotdev/vrl/pull/2076)!*\n- `match_datadog_query` now evaluates some attribute and tag wildcard patterns faster, including `*foo` and `*foo*`. Match results stay the same.\n\n  *Thanks to [gwenaskell](https://github.com/gwenaskell) for contributing PRs [#2097](https://github.com/vectordotdev/vrl/pull/2097), [#2086](https://github.com/vectordotdev/vrl/pull/2086)!*\n\n#### Fixes\n\n- VRL now names the correct operator when `>`, `<`, or `<=` fails on incompatible operands.\n\n  *Thanks to [pront](https://github.com/pront) for contributing PR [#2114](https://github.com/vectordotdev/vrl/pull/2114)!*\n"
}
