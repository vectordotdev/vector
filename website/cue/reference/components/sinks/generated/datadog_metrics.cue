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
			Aggregate interval-less counters into processing-time seconds before request batching.

			Enable only on the final sink exporting to Datadog intake, after forwarding and
			identity-changing processing. Leave disabled on intermediary Vector forwarding sinks.

			Disabled by default. When enabled, API COUNT timestamps represent receipt at the sink,
			not source event time: late or buffered increments join the current open second. Values
			with an interval (API RATE), gauges, and sketches keep their existing behavior.

			Merged COUNTs retain the first contribution's `source_type_name` and origin attribution.
			This includes an absent source type. If any contribution requests no indexing, the entire
			sum is no-index.

			Contributions in a bucket must have matching units; empty units count as absent.
			Mismatches, including absent-versus-present units, are dropped with an error and a
			dropped-event count. Their delivery finalizers are permanently rejected, which can reject
			the input batch. Accepted contributions retain the first unit. Callers must preserve
			compatible unit semantics across seconds.

			Pending counts use the series batch byte and event limits. Reaching a limit applies
			backpressure until the second closes instead of flushing partial counts. Graceful shutdown
			also waits for the open second to close, adding at most one second before the normal drain.
			This in-memory aggregation does not survive a forced shutdown, and its monotonic timestamp
			watermark is not persisted across restarts.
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
