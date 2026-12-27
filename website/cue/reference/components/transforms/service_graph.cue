package metadata

components: transforms: service_graph: {
	title: "Service Graph"

	description: """
		Builds request counters and latency histograms for service dependencies
		from OpenTelemetry traces. Accepts both flattened and preserved OTLP events.
		"""

	classes: {
		development:   "beta"
		egress_method: "stream"
		stateful:      true
	}

	features: {
		aggregate: {}
		convert:   {}
	}

	support: {
		requirements: []
		warnings: [
			"""
				Route both sides of each request to the same transform instance. This also
				applies to messaging spans linked across different traces. Send a separate
				copy to a trace sink if you need to retain the original traces.
				""",
		]
	}

	configuration: generated.components.transforms.service_graph.configuration & {
		dimensions: type: array: examples: [["region"]]
	}

	input: {
		logs:    false
		metrics: null
		traces:  true
	}

	output: metrics: "": {
		description: "Incremental request, failure and span counters, plus client and server latency histograms in seconds."
	}

	examples: [{
		title: "Count database calls"
		notes: """
			The client span identifies the database, so Vector can count the call
			without waiting for a server span. The example shows the request counter.
			Vector also emits two latency histograms using the client duration.
			"""
		configuration: {
			metrics_flush_interval_ms: 0
		}
		input: [{
			trace: {
				trace_id: "00000000000000000000000000000010"
				span_id:  "0000000000000001"
				name:     "query"
				kind:     3
				resources: "service.name": "checkout"
				attributes: "db.name":     "ledger"
				start_time_unix_nano: "2023-11-14T22:13:20Z"
				end_time_unix_nano:   "2023-11-14T22:13:20.012Z"
			}
		}]
		output: [{
			metric: {
				kind: "incremental"
				name: "traces_service_graph_request_total"
				tags: {
					client:          "checkout"
					server:          "ledger"
					connection_type: "database"
					failed:          "false"
				}
				counter: value: 1.0
			}
		}]
	}]

	how_it_works: {
		pairing: {
			title: "Matching spans"
			body: """
				Vector matches a server span to its client by trace ID and parent span ID.
				A consumer can identify a producer by its parent or by span links.
				A producer can match multiple consumers until its own timeout.
				Each span needs a resource with a nonempty `service.name`.

				For each edge, Vector emits `traces_service_graph_request_total`,
				`traces_service_graph_request_client` and `traces_service_graph_request_server`.
				An error on either side also increments `traces_service_graph_request_failed_total`.
				Latency is measured in seconds. By default, histograms use the explicit
				bounds in `latency_histogram_buckets`. Set `exponential_histogram_max_size`
				to a value such as 160 to enable adaptive base-2 buckets. Leave the
				explicit bounds at their defaults when using this option.

				Each histogram tracks zero durations separately and merges adjacent
				buckets when the positive range grows beyond the configured limit.
				OTLP exports use native exponential histograms. Other sinks receive
				equivalent explicit buckets. If another transform changes the bucket
				layout or totals, OTLP export falls back to explicit buckets.
				"""
		}
		expiration: {
			title: "Incomplete traces"
			body: """
				Choose `store.ttl_ms` to cover the expected arrival gap between spans.
				With virtual nodes enabled, an expired client connects to its first
				configured peer attribute or to `unknown`. A root server connects
				to `user`. The missing side has zero duration.

				Other unmatched spans increment `traces_service_graph_unpaired_spans_total`.
				When the store is full, new spans that cannot be matched increment
				`traces_service_graph_dropped_spans_total`. Shutdown expires pending spans
				and flushes the remaining increments.
				"""
		}
	}
}
