package metadata

generated: components: sinks: gcp_chronicle_unstructured: configuration: {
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
					default: 1000000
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
	customer_id: {
		description: "The Unique identifier (UUID) corresponding to the Chronicle instance."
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
			The endpoint to send data to.

			Exactly one of `endpoint` or `region` must be set.
			"""
		required:              false
		required_one_of:       ["endpoint", "region"]
		required_one_of_group: "region_or_endpoint"
		type: string: examples: ["http://127.0.0.1:8080", "http://example.com:12345"]
	}
	fallback_log_type: {
		description: "The default `log_type` to attach to events if the template in `log_type` cannot be resolved."
		required:    false
		type: string: examples: ["VECTOR_DEV"]
	}
	labels: {
		description: "A set of labels that are attached to each batch of events."
		required:    false
		type: object: {
			examples: [{
				source: "vector"
				tenant: "marketing"
			}]
			options: "*": {
				description: "A Chronicle label."
				required:    true
				type: string: {}
			}
		}
	}
	log_type: {
		description: """
			The type of log entries in a request.

			This must be one of the [supported log types][unstructured_log_types_doc], otherwise
			Chronicle rejects the entry with an error.

			[unstructured_log_types_doc]: https://cloud.google.com/chronicle/docs/ingestion/parser-list/supported-default-parsers
			"""
		required: true
		type: string: {
			examples: ["WINDOWS_DNS", "{{ log_type }}"]
			syntax:   "template"
		}
	}
	namespace: {
		description: "User-configured environment namespace to identify the data domain the logs originated from."
		required:    false
		type: string: {
			examples: ["production", "production-{{ namespace }}"]
			syntax:   "template"
		}
	}
	region: {
		description: """
			The GCP region to use.

			Exactly one of `endpoint` or `region` must be set.
			"""
		required:              false
		required_one_of:       ["endpoint", "region"]
		required_one_of_group: "region_or_endpoint"
		type: string: enum: {
			asia:      "APAC region (this is the same as the Singapore region endpoint retained for backwards compatibility)"
			canada:    "Canada Region"
			dammam:    "Dammam Region"
			doha:      "Doha Region"
			eu:        "European Multi region"
			frankfurt: "Frankfurt Region"
			london:    "London Region"
			mumbai:    "Mumbai Region"
			paris:     "Paris Region"
			singapore: "Singapore Region"
			sydney:    "Sydney Region"
			são_paulo: "São Paulo Region"
			tel_aviv:  "Tel Aviv Region"
			tokyo:     "Tokyo Region"
			turin:     "Turin Region"
			us:        "US Multi region"
			zurich:    "Zurich Region"
		}
	}
	request: {
		description: """
			Middleware settings for outbound requests.

			Various settings can be configured, such as concurrency and rate limits, timeouts, and retry behavior.

			Note that the retry backoff policy follows the Fibonacci sequence.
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
