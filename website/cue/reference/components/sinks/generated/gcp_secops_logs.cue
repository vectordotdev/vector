package metadata

generated: components: sinks: gcp_secops_logs: configuration: {
	acknowledgements: {
		description: """
			Controls how acknowledgements are handled for this sink.

			See [End-to-end Acknowledgements][e2e_acks] for more information on how event acknowledgement is handled.

			[e2e_acks]: https://vector.dev/docs/architecture/end-to-end-acknowledgements/
			"""
		required: false
		type:     _schemaDefinitions["bool_or_struct::vector_core::config::AcknowledgementsConfig"]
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
				type: uint: {
					default: 2000000
					unit:    "bytes"
				}
			}
			max_events: {
				description: "The maximum size of a batch before it is flushed."
				required:    false
				type: uint: unit: "events"
			}
			timeout_secs: {
				description: "The maximum age of a batch before it is flushed."
				required:    false
				type: float: {
					default: 15.0
					unit:    "seconds"
				}
			}
		}
	}
	compression: {
		description: """
			Compression configuration.

			All compression algorithms use the default compression level unless otherwise specified.
			"""
		required: false
		type: string: {
			default: "none"
			enum: {
				gzip: """
					[Gzip][gzip] compression.

					[gzip]: https://www.gzip.org/
					"""
				none: "No compression."
			}
		}
	}
	credentials_path: {
		description: """
			Path to a [service account][gcp_service_account_credentials] or
			[Workload Identity Federation][gcp_workload_identity_federation] (`external_account`)
			credentials JSON file.

			If unset, the `GOOGLE_APPLICATION_CREDENTIALS` environment variable is checked. If that
			is also unset, Vector will attempt to fetch credentials from the Compute Engine metadata
			service if running on a GCE instance.

			Token requests for these credentials do not use the component's `proxy` settings. To send them
			through a proxy, set the `HTTPS_PROXY` (or `HTTP_PROXY`) environment variable.

			[gcp_service_account_credentials]: https://cloud.google.com/docs/authentication/production#manually
			[gcp_workload_identity_federation]: https://cloud.google.com/iam/docs/workload-identity-federation
			"""
		required: false
		type: string: {}
	}
	customer_id: {
		description: "The unique identifier (UUID) of the Google Security Operations instance."
		required:    true
		type: string: examples: ["c8c65bfa-5f2c-42d4-9189-64bb7b939f2c"]
	}
	encoding: {
		description: """
			Encoding configuration.
			Configures how events are encoded into raw bytes.
			The selected encoding also determines which input types (logs, metrics, traces) are supported.
			"""
		required: true
		type:     _schemaDefinitions["codecs::encoding::config::EncodingConfig"]
	}
	endpoint: {
		description: """
			The origin to send requests to, instead of `https://{location}-chronicle.googleapis.com`.

			Only the scheme, host and port are used. `location` is still required, because it is part
			of the request path. The scheme must be `https`, because requests carry an OAuth token;
			`http` is accepted only for a loopback host, such as a local test server.
			"""
		required: false
		type: string: examples: ["https://chronicle.us.rep.googleapis.com", "http://127.0.0.1:8080"]
	}
	fallback_log_type: {
		description: """
			The log type to use when the `log_type` template cannot be rendered or renders to an empty
			string.
			"""
		required: false
		type: string: examples: ["VECTOR_DEV"]
	}
	forwarder: {
		description: "The full resource name of the forwarder to attribute the logs to."
		required:    false
		type: string: examples: [
			"projects/my-secops-project/locations/us/instances/c8c65bfa-5f2c-42d4-9189-64bb7b939f2c/forwarders/my-forwarder"
		]
	}
	labels: {
		description: "A set of labels that are attached to each log."
		required:    false
		type: object: {
			examples: [{
				source: "vector"
				tenant: "marketing"
			}]
			options: "*": {
				description: "A Google SecOps label."
				required:    true
				type: string: {}
			}
		}
	}
	location: {
		description: """
			The location of the instance.

			The location is the `locations/{location}` part of the request path and, unless `endpoint`
			is set, the prefix of the host name `{location}-chronicle.googleapis.com`.
			"""
		required: true
		type: string: examples: ["us", "europe-west2"]
	}
	log_type: {
		description: """
			The log type of the events, which selects the Google Security Operations parser.

			Google rejects requests for log types outside the [supported list][log_types].

			[log_types]: https://cloud.google.com/chronicle/docs/ingestion/parser-list/supported-default-parsers
			"""
		required: true
		type: string: {
			examples: ["WINDOWS_DNS", "{{ log_type }}"]
			syntax:   "template"
		}
	}
	namespace: {
		description: """
			The environment namespace to identify the data domain the logs originated from.

			It is sent with each log. An empty rendered value is not sent.
			"""
		required: false
		type: string: {
			examples: ["production", "production-{{ namespace }}"]
			syntax:   "template"
		}
	}
	project_id: {
		description: "The ID of the Google Cloud project that hosts the instance."
		required:    true
		type: string: examples: ["my-secops-project"]
	}
	request: {
		description: """
			Middleware settings for outbound requests.

			The `retry_*` settings shape the Fibonacci back-off. Each retry also waits at least the
			Chronicle API minimum: 1 second, or after a 429 response 30 seconds that double with each
			consecutive 429 up to the larger of 300 seconds and `retry_max_duration_secs`, plus up to
			20% with `retry_jitter_mode` set to `Full`. So `retry_max_duration_secs` does not bound
			the wait after a 429.

			As in other Vector sinks, `rate_limit_num` limits the requests that start in each
			`rate_limit_duration_secs` window. Retries of a request do not count against it.
			"""
		required: false
		type:     _schemaDefinitions["derived::vector::sinks::util::service::TowerRequestConfig::c01c924c3c7445635044bd00"]
	}
	tls: {
		description: "TLS configuration."
		required:    false
		type:        _schemaDefinitions["core::option::Option<vector_core::tls::settings::TlsConfig>"]
	}
}
