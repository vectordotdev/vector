package metadata

generated: components: sinks: ydb_topic: configuration: {
	acknowledgements: {
		description: """
			Controls how acknowledgements are handled for this sink.

			See [End-to-end Acknowledgements][e2e_acks] for more information on how event acknowledgement is handled.

			[e2e_acks]: https://vector.dev/docs/architecture/end-to-end-acknowledgements/
			"""
		required: false
		type:     _schemaDefinitions["vector_core::config::AcknowledgementsConfig"]
	}
	auth: {
		description: "Authentication settings for YDB."
		required:    false
		type: object: options: {
			key_file: {
				description:   "Path to the JSON service account key file."
				relevant_when: #"strategy = "service_account_key""#
				required:      true
				type: string: examples: ["/etc/vector/sa-key.json"]
			}
			password: {
				description:   "The password."
				relevant_when: #"strategy = "static""#
				required:      true
				type: string: {}
			}
			strategy: {
				description: """
					The authentication strategy used to connect to YDB.

					See the YDB [authentication documentation][ydb_auth_docs] for details about each strategy.

					[ydb_auth_docs]: https://ydb.tech/docs/en/reference/ydb-sdk/auth
					"""
				required: false
				type: string: {
					default: "anonymous"
					enum: {
						access_token: "A static access token, such as an IAM token."
						anonymous:    "Anonymous access (no credentials)."
						environment: """
							Credentials selected from environment variables, the same way the YDB Go SDK
							(`ydb-go-sdk-auth-environ`) does.

							The following variables are checked in order: `YDB_SERVICE_ACCOUNT_KEY_FILE_CREDENTIALS`,
							`YDB_ANONYMOUS_CREDENTIALS`, `YDB_METADATA_CREDENTIALS`, `YDB_ACCESS_TOKEN_CREDENTIALS`.
							"""
						metadata:            "Token from the Yandex Cloud virtual machine metadata service."
						service_account_key: "Authorized key file of a Yandex Cloud service account."
						static:              "Login and password of a YDB built-in user."
					}
				}
			}
			token: {
				description:   "The access token."
				relevant_when: #"strategy = "access_token""#
				required:      true
				type: string: {}
			}
			user: {
				description:   "The user name."
				relevant_when: #"strategy = "static""#
				required:      true
				type: string: examples: ["root"]
			}
		}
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
					default: 8388608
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
	codec: {
		description: """
			Compression codec applied to messages written to the topic.

			All of the supported codecs can be decoded by the YDB Go SDK
			(`ydb-go-sdk/v3/topic`) readers without registering custom decoders.
			"""
		required: false
		type: string: {
			default: "raw"
			enum: {
				auto: "Let the SDK periodically sample messages to choose between `raw` and `gzip` among the codecs allowed by the topic."
				gzip: "Compress messages with gzip."
				raw: """
					Write messages without compression.

					Compression is applied to every message separately, so short messages, such as
					log lines, barely shrink. Writing them uncompressed saves CPU.
					"""
			}
		}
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
			The YDB connection string.

			Uses the same format as the YDB Go SDK (`ydb.Open`): `grpc://` or `grpcs://` (TLS) scheme,
			host, explicit port, and an absolute database path. Set the path in the URL or in
			the `database` query parameter. Set credentials in `auth` and the CA certificate in `tls.ca_file`.
			"""
		required: true
		type: string: examples: [
			"grpc://localhost:2136/local",
			"grpcs://ydb.serverless.yandexcloud.net:2135/?database=/ru-central1/b1gxxx/etnxxx",
		]
	}
	partition_id: {
		description: "Write all messages to the given partition instead of routing them by producer ID."
		required:    false
		type: int: examples: [
			0
		]
	}
	producer_id: {
		description: """
			The producer ID of the write session.

			By default the producer ID is also the message group ID for partition routing.
			Omit this setting when multiple Vector instances share a configuration. The SDK
			generates a UUID each time it opens a writer. If set, the ID must be unique
			among concurrently active writers to the topic.
			"""
		required: false
		type: string: {}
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
		description: """
			TLS settings for the connection to YDB.

			TLS is enabled by using the `grpcs://` scheme in `endpoint`.
			"""
		required: false
		type: object: options: ca_file: {
			description: """
				Path to a PEM-encoded CA certificate used to verify the YDB server certificate.

				The SDK verifies each server against its own hostname. When omitted,
				the SDK uses the system root certificates.
				"""
			required: false
			type: string: examples: ["/etc/ssl/certs/ydb-ca.pem"]
		}
	}
	topic: {
		description: """
			The topic path to write to.

			A relative path is resolved against the database.
			"""
		required: true
		type: string: examples: ["vector/logs"]
	}
}
