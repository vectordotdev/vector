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
				A root server is independent of its children. If several distinct
				server spans arrive before the same client, the last server supplies
				the labels and latency for one request. An error on any of those
				spans marks the request as failed. Without a client, each server
				expires separately. If the client arrives first, it pairs with the
				first matching server.

				A consumer can match several producers through links. If no link
				matches, the parent is also eligible. The first matching route
				wins, so the parent never adds a second request to a linked edge.
				Database attributes apply only to client spans. Producers remain
				available for messaging even when they have database attributes.
				A producer can match multiple consumers until its own timeout.
				Vector remembers up to `store.max_items` recent producer and consumer
				pairs to avoid counting repeated deliveries. Replays after eviction or
				expiration can still count again. With acknowledgements enabled,
				retries of a failed pair can produce new metrics. A duplicate that
				arrives during delivery shares the original result. When a replay
				includes both endpoints in one event or source batch, it follows
				the delivery of the replayed pairs. A producer replayed alone
				follows its original fan-out until expiry. Vector also uses this
				conservative behavior if it cannot identify a shared batch or if
				the batch has left its bounded history.
				For consumers still waiting on other links, Vector separately tracks
				up to `store.max_items` recent matches. If a replay adds a link or
				the match has left this history, Vector also waits for the replayed
				producer's other deliveries, which can include unrelated failures.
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
				Send increments directly to OTLP to retain exponential histograms.
				Vector also records fixed buckets, including overflow, for other sinks.
				OTLP uses those buckets after conversion to cumulative metrics or
				changes to the distribution. Leave exponential histograms disabled
				when aggregating increments downstream to keep the OTLP type stable.
				Memory for adaptive counts grows with the number of active label
				sets and the bucket limit. Start with 160 buckets and avoid dimensions
				with many unique values, such as request IDs.
				"""
		}
		delivery: {
			title: "Flushing metrics and acknowledgements"
			body: """
				Vector emits incremental metrics at the configured interval, on shutdown,
				or early to bound buffered series and pending acknowledgements. A flush
				limits memory within Vector. It does not limit the number of distinct
				series written to a backend.

				With end-to-end acknowledgements, a sender can wait for span expiration,
				the next expiration scan, the next flush and sink delivery. The default
				flush interval is 15 seconds. Choose intervals that fit your exporter's
				timeout. A sender that waits before sending the peer span can prevent
				the spans from matching.
				"""
		}
		prometheus: {
			title: "Exporting to Prometheus"
			body: """
				Keep `metrics_flush_interval_ms` well below the Prometheus exporter's
				`flush_period_secs` so a delayed flush does not reset a counter or
				histogram. The default intervals are 15 and 60 seconds, respectively.

				Dimension names preserve punctuation. For Prometheus text output,
				use label names containing letters, digits and underscores. For example,
				rename `client_http.method` to `client_http_method` on the Prometheus
				branch with a `remap` transform. Check for an existing destination tag
				before renaming it. Apply the same rule to server dimensions.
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
				A consumer waiting for several producers uses a slot per distinct
				link. Its first slot can also track a fallback parent. When no candidate
				matches, Vector counts the consumer once. If capacity prevented storing
				all candidates, it counts as dropped instead of unpaired.
				When the store is full, new spans that cannot be matched increment
				`traces_service_graph_dropped_spans_total`. Shutdown expires pending spans
				and flushes the remaining increments.
				"""
		}
	}
}
