package metadata

generated: components: sinks: gcp_pubsub: configuration: {
	acknowledgements: {
		description: """
			Controls how acknowledgements are handled for this sink.

			See [End-to-end Acknowledgements][e2e_acks] for more information on how event acknowledgement is handled.

			[e2e_acks]: https://vector.dev/docs/architecture/end-to-end-acknowledgements/
			"""
		required: false
		type:     _schemaDefinitions["bool_or_struct::vector_core::config::AcknowledgementsConfig"]
	}
	api_key: {
		description: """
			An [API key][gcp_api_key].

			Either an API key or a path to a service account credentials JSON file can be specified.

			If both are unset, the `GOOGLE_APPLICATION_CREDENTIALS` environment variable is checked for a filename. If no
			filename is named, an attempt is made to fetch an instance service account for the compute instance the program is
			running on. If this is not on a GCE instance, then you must define it with an API key or service account
			credentials JSON file.

			[gcp_api_key]: https://cloud.google.com/docs/authentication/api-keys
			"""
		required: false
		type: string: {}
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
					default: 10000000
					unit:    "bytes"
				}
			}
			max_events: {
				description: "The maximum size of a batch before it is flushed."
				required:    false
				type: uint: {
					default: 1000
					unit:    "events"
				}
			}
			timeout_secs: {
				description: "The maximum age of a batch before it is flushed."
				required:    false
				type: float: {
					default: 1.0
					unit:    "seconds"
				}
			}
		}
	}
	credentials_path: {
		description: """
			Path to a [service account][gcp_service_account_credentials] or
			[Workload Identity Federation][gcp_workload_identity_federation] (`external_account`)
			credentials JSON file.

			Either an API key or a path to a service account credentials JSON file can be specified.

			If both are unset, the `GOOGLE_APPLICATION_CREDENTIALS` environment variable is checked for a filename. If no
			filename is named, an attempt is made to fetch an instance service account for the compute instance the program is
			running on, using Vector's proxy settings if configured. If this is not on a GCE instance, then you must define it with an API key or service account
			credentials JSON file.

			Token requests for service account key files and `external_account` credentials ignore proxy settings in the configuration file. To send them
			through a proxy, set the `HTTPS_PROXY` (or `HTTP_PROXY`) environment variable.

			[gcp_service_account_credentials]: https://cloud.google.com/docs/authentication/production#manually
			[gcp_workload_identity_federation]: https://cloud.google.com/iam/docs/workload-identity-federation
			"""
		required: false
		type: string: {}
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
			The endpoint to which to publish events.

			The scheme (`http` or `https`) must be specified. No path should be included since the paths defined
			by the [`GCP Pub/Sub`][pubsub_api] API are used.

			The trailing slash `/` must not be included.

			[pubsub_api]: https://cloud.google.com/pubsub/docs/reference/rest
			"""
		required: false
		type: string: {
			default:  "https://pubsub.googleapis.com/"
			examples: ["https://us-central1-pubsub.googleapis.com"]
		}
	}
	project: {
		description: "The project name to which to publish events."
		required:    true
		type: string: examples: ["vector-123456"]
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
	tls: {
		description: "TLS configuration."
		required:    false
		type:        _schemaDefinitions["core::option::Option<vector_core::tls::settings::TlsConfig>"]
	}
	topic: {
		description: "The topic within the project to which to publish events."
		required:    true
		type: string: examples: ["this-is-a-topic"]
	}
}
