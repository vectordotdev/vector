package metadata

generated: components: sinks: datadog_metrics: configuration: {
	acknowledgements: {
		description: """
			Controls how acknowledgements are handled for this sink.

			See [End-to-end Acknowledgements][e2e_acks] for more information on how event acknowledgement is handled.

			[e2e_acks]: https://vector.dev/docs/architecture/end-to-end-acknowledgements/
			"""
		required: false
		type:     _schemaDefinitions["vector_core::config::AcknowledgementsConfig"]
	}
	aggregate_counts: {
		description: """
			Aggregate a dedicated input of untimestamped incremental COUNTs before request batching.

			Disabled by default. Enable only on the final sink exporting directly to Datadog intake,
			after identity-changing processing. This uses the intake's standard tag normalization;
			intermediary sinks and proxies enabling arbitrary tag values are unsupported.

			When enabled, only incremental counters without an interval or timestamp are accepted.
			Other metric types, absolute counters, RATEs, and explicitly timestamped COUNTs are dropped
			with an error and permanently rejected delivery finalizers. Send them to another sink with
			this option disabled so timestamps and normal batching are preserved. Choose that sink's
			batch timeout for its remaining traffic. Rejection can reject the entire upstream input batch.

			COUNT timestamps represent receipt at this sink. Merged COUNTs retain the first
			contribution's `source_type_name` and origin attribution, including an absent source type.
			If any accepted contribution requests no indexing, the entire sum is no-index. Units in
			one bucket must match; empty units count as absent. Unit mismatches are rejected with an
			error and dropped-event count. Callers must preserve compatible units across seconds.

			Pending counts use the series batch byte and event limits. Reaching a limit applies
			backpressure rather than flushing partial counts. Use independent COUNT ingress and
			appropriate buffers when other metric traffic requires latency isolation: branches of a
			shared source can still propagate backpressure to one another.

			A backwards wall-clock correction holds pending COUNTs until UTC closes their next
			unexported second. This can delay emission and graceful shutdown by the rollback gap;
			the memory limits still apply. Otherwise shutdown waits at most one second before the
			normal drain. This in-memory state and its watermark do not survive forced shutdowns or
			restarts, which require separate durability guarantees.
			"""
		required: false
		type: bool: default: false
	}
	batch: {
		description: "Event batching behavior."
		required:    false
		type: object: options: {
			max_bytes: {
				description: """
					The maximum size of a batch that is processed by a sink.

					This is based on the uncompressed size of the batched events, before they are
					serialized or compressed.
					"""
				required: false
				type: uint: unit: "bytes"
			}
			max_events: {
				description: "The maximum size of a batch before it is flushed."
				required:    false
				type: uint: {
					default: 100000
					unit:    "events"
				}
			}
			timeout_secs: {
				description: "The maximum age of a batch before it is flushed."
				required:    false
				type: float: {
					default: 2.0
					unit:    "seconds"
				}
			}
		}
	}
	default_api_key: {
		description: """
			The default Datadog [API key][api_key] to use in authentication of HTTP requests.

			If an event has a Datadog [API key][api_key] set explicitly in its metadata, it takes
			precedence over this setting.

			This value can also be set by specifying the `DD_API_KEY` environment variable.
			The value specified here takes precedence over the environment variable.

			[api_key]: https://docs.datadoghq.com/api/?lang=bash#authentication
			[global_options]: /docs/reference/configuration/global-options/#datadog
			"""
		required: false
		type: string: examples: ["${DATADOG_API_KEY_ENV_VAR}", "ef8d5de700e7989468166c40fc8a0ccd"]
	}
	default_namespace: {
		description: """
			Sets the default namespace for any metrics sent.

			This namespace is only used if a metric has no existing namespace. When a namespace is
			present, it is used as a prefix to the metric name, and separated with a period (`.`).
			"""
		required: false
		type: string: examples: ["myservice"]
	}
	endpoint: {
		description: """
			The endpoint to send observability data to.

			The endpoint must be an absolute HTTP(S) URL. A missing scheme defaults
			to `https`. The API path should NOT be specified as this is handled by
			the sink.

			If set, overrides the `site` option.
			"""
		required: false
		type: string: examples: ["http://127.0.0.1:8080", "http://example.com:12345"]
	}
	request: {
		description: """
			Middleware settings for outbound requests.

			Various settings can be configured, such as concurrency and rate limits, timeouts, and retry behavior.

			Note that the retry backoff policy follows the Fibonacci sequence.
			"""
		required: false
		type:     _schemaDefinitions["vector::sinks::util::service::TowerRequestConfig"]
	}
	series_api_version: {
		description: """
			Controls which Datadog series API endpoint is used to submit metrics.

			Defaults to `v3` (`/api/intake/metrics/v3/series`). Set to `v2` (`/api/v2/series`)
			if you need to use the v2 endpoint.
			"""
		required: false
		type: string: {
			default: "v3"
			enum: {
				v2: "Use the v2 series endpoint (`/api/v2/series`)."
				v3: """
					Use the v3 series endpoint (`/api/intake/metrics/v3/series`).

					Columnar protobuf format with dictionary-based string deduplication and delta
					encoding. More efficient than v2 for workloads with many metrics that share
					common tags or names.

					This is the recommended and default endpoint.
					"""
			}
		}
	}
	site: {
		description: """
			The Datadog [site][dd_site] to send observability data to.

			This value can also be set by specifying the `DD_SITE` environment variable.
			The value specified here takes precedence over the environment variable.

			If not specified by the environment variable, a default value of
			`datadoghq.com` is taken.

			[dd_site]: https://docs.datadoghq.com/getting_started/site
			"""
		required: false
		type: string: examples: ["us3.datadoghq.com", "datadoghq.eu"]
	}
	tls: {
		description: "Configures the TLS options for incoming/outgoing connections."
		required:    false
		type:        _schemaDefinitions["core::option::Option<vector_core::tls::settings::TlsEnableableConfig>"]
	}
}
