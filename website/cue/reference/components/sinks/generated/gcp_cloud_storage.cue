package metadata

generated: components: sinks: gcp_cloud_storage: configuration: {
	acknowledgements: {
		description: """
			Controls how acknowledgements are handled for this sink.

			See [End-to-end Acknowledgements][e2e_acks] for more information on how event acknowledgement is handled.

			[e2e_acks]: https://vector.dev/docs/architecture/end-to-end-acknowledgements/
			"""
		required: false
		type:     _schemaDefinitions["vector_core::config::AcknowledgementsConfig"]
	}
	acl: {
		description: """
			The Predefined ACL to apply to created objects.

			For more information, see [Predefined ACLs][predefined_acls].

			[predefined_acls]: https://cloud.google.com/storage/docs/access-control/lists#predefined-acl
			"""
		required: false
		type: string: enum: {
			"authenticated-read": """
				Bucket/object can be read by authenticated users.

				The bucket/object owner is granted the `OWNER` permission, and anyone authenticated Google
				account holder is granted the `READER` permission.
				"""
			"bucket-owner-full-control": """
				Object is semi-private.

				Both the object owner and bucket owner are granted the `OWNER` permission.

				Only relevant when specified for an object: this predefined ACL is otherwise ignored when
				specified for a bucket.
				"""
			"bucket-owner-read": """
				Object is private, except to the bucket owner.

				The object owner is granted the `OWNER` permission, and the bucket owner is granted the
				`READER` permission.

				Only relevant when specified for an object: this predefined ACL is otherwise ignored when
				specified for a bucket.
				"""
			private: """
				Bucket/object are private.

				The bucket/object owner is granted the `OWNER` permission, and no one else has
				access.
				"""
			"project-private": """
				Bucket/object are private within the project.

				Project owners and project editors are granted the `OWNER` permission, and anyone who is
				part of the project team is granted the `READER` permission.

				This is the default.
				"""
			"public-read": """
				Bucket/object can be read publicly.

				The bucket/object owner is granted the `OWNER` permission, and all other users, whether
				authenticated or anonymous, are granted the `READER` permission.
				"""
		}
	}
	api_key: {
		deprecated:         true
		deprecated_message: "API keys are not supported by Google Cloud Storage; use `credentials_path` or default GCE credentials instead."
		description: """
			An [API key][gcp_api_key].

			[gcp_api_key]: https://cloud.google.com/docs/authentication/api-keys
			"""
		required: false
		type: string: {}
	}
	batch: {
		description: "Event batching behavior."
		required:    false
		type:        _schemaDefinitions["vector::sinks::util::batch::BatchConfig<vector::sinks::util::batch::BulkSizeBasedDefaultBatchSettings>"]
	}
	batch_encoding: {
		description: """
			Batch encoding configuration for columnar formats.

			When set, events are encoded together as a batch in a columnar format (Parquet)
			instead of the standard per-event framing-based encoding. The columnar format handles
			its own internal compression, so the top-level `compression` setting is bypassed and
			`content_encoding` cannot be set.

			The `encoding` option is still required when this is set, so provide a placeholder such as
			`encoding.codec: text`. The codec and `framing` are not used to encode events in this mode, but
			`encoding.only_fields`, `encoding.except_fields`, and `encoding.timestamp_format` still apply.
			"""
		required: false
		type:     _schemaDefinitions["derived::466e71b29a04b1b79567cf0b"]
	}
	bucket: {
		description: "The GCS bucket name."
		required:    true
		type: string: examples: ["my-bucket"]
	}
	cache_control: {
		description: """
			Sets the `Cache-Control` header for the created objects.

			Directly comparable to the `Cache-Control` HTTP header.
			"""
		required: false
		type: string: examples: ["no-transform"]
	}
	compression: {
		description: """
			Compression configuration.

			All compression algorithms use the default compression level unless otherwise specified.

			Some cloud storage API clients and browsers handle decompression transparently, so
			depending on how they are accessed, files may not always appear to be compressed.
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
				snappy: """
					[Snappy][snappy] compression.

					[snappy]: https://github.com/google/snappy/blob/main/docs/README.md
					"""
				zlib: """
					[Zlib][zlib] compression.

					[zlib]: https://zlib.net/
					"""
				zstd: """
					[Zstandard][zstd] compression.

					[zstd]: https://facebook.github.io/zstd/
					"""
			}
		}
	}
	content_encoding: {
		description: """
			Overrides what content encoding has been applied to the object.

			Directly comparable to the `Content-Encoding` HTTP header.

			If not specified, the compression scheme used dictates this value.

			This cannot be set when `batch_encoding` is configured.
			"""
		required: false
		type: string: examples: ["gzip", "zstd"]
	}
	content_type: {
		description: """
			Overrides the MIME type of the created objects.

			Directly comparable to the `Content-Type` HTTP header.

			If not specified, defaults to the encoder's content type.
			"""
		required: false
		type: string: examples: ["text/plain; charset=utf-8", "application/gzip"]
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
	dangerously_allow_unconfined_template_resolution: {
		description: """
			Disable all template confinement checks for this sink.

			**DANGEROUS — disables a security control.**

			Bypasses both startup validation and runtime confinement for every
			templated field on this sink. When enabled, a log producer that
			controls any field used in a template can write to arbitrary keys,
			paths, or routing destinations. This flag is a full opt-out: it
			disables confinement even for templates that have a usable static
			prefix.
			"""
		required: false
		type: bool: default: false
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
		description: "API endpoint for Google Cloud Storage"
		required:    false
		type: string: {
			default:  "https://storage.googleapis.com/"
			examples: ["http://localhost:9000"]
		}
	}
	filename_append_uuid: {
		description: """
			Whether or not to append a UUID v4 token to the end of the object key.

			The UUID is appended to the timestamp portion of the object key, such that if the object key
			generated is `date=2022-07-18/1658176486`, setting this field to `true` results
			in an object key that looks like `date=2022-07-18/1658176486-30f6652c-71da-4f9f-800d-a1189c47c547`.

			This ensures there are no name collisions, and can be useful in high-volume workloads where
			object keys must be unique.
			"""
		required: false
		type: bool: default: true
	}
	filename_extension: {
		description: """
			The filename extension to use in the object key.

			If not specified, the extension is determined by the compression scheme used.
			"""
		required: false
		type: string: {}
	}
	filename_time_format: {
		description: """
			The timestamp format for the time component of the object key.

			By default, object keys are appended with a timestamp that reflects when the objects are
			sent to S3, such that the resulting object key is functionally equivalent to joining the key
			prefix with the formatted timestamp, such as `date=2022-07-18/1658176486`.

			This would represent a `key_prefix` set to `date=%F/` and the timestamp of Mon Jul 18 2022
			20:34:44 GMT+0000, with the `filename_time_format` being set to `%s`, which renders
			timestamps in seconds since the Unix epoch.

			Supports the common [`strftime`][chrono_strftime_specifiers] specifiers found in most
			languages.

			When set to an empty string, no timestamp is appended to the key prefix.

			[chrono_strftime_specifiers]: https://docs.rs/chrono/latest/chrono/format/strftime/index.html#specifiers
			"""
		required: false
		type: string: default: "%s"
	}
	framing: {
		description: "Framing configuration."
		required:    false
		type:        _schemaDefinitions["codecs::encoding::framing::framer::FramingConfig"]
	}
	key_prefix: {
		description: """
			A prefix to apply to all object keys.

			Prefixes are useful for partitioning objects, such as by creating an object key that
			stores objects under a particular directory. If using a prefix for this purpose, it must end
			in `/` in order to act as a directory path. A trailing `/` is **not** automatically added.
			"""
		required: false
		type: string: {
			examples: [
				"date=%F/",
				"date=%F/hour=%H/",
				"year=%Y/month=%m/day=%d/",
				"application_id={{ application_id }}/date=%F/",
			]
			syntax: "template"
		}
	}
	metadata: {
		description: """
			The set of metadata `key:value` pairs for the created objects.

			For more information, see the [custom metadata][custom_metadata] documentation.

			[custom_metadata]: https://cloud.google.com/storage/docs/metadata#custom-metadata
			"""
		required: false
		type: object: options: "*": {
			description: "A key/value pair."
			required:    true
			type: string: {}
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
	storage_class: {
		description: """
			The storage class for created objects.

			For more information, see the [storage classes][storage_classes] documentation.

			[storage_classes]: https://cloud.google.com/storage/docs/storage-classes
			"""
		required: false
		type: string: enum: {
			ARCHIVE:  "Archive storage."
			COLDLINE: "Coldline storage."
			NEARLINE: "Nearline storage."
			STANDARD: """
				Standard storage.

				This is the default.
				"""
		}
	}
	timezone: {
		description: """
			Timezone to use for any date specifiers in template strings.

			This can refer to any valid timezone as defined in the [TZ database][tzdb], or "local" which refers to the system local timezone. It will default to the [globally configured timezone](https://vector.dev/docs/reference/configuration/global-options/#timezone).

			[tzdb]: https://en.wikipedia.org/wiki/List_of_tz_database_time_zones
			"""
		required: false
		type: string: examples: ["local", "America/New_York", "EST5EDT"]
	}
	tls: {
		description: "TLS configuration."
		required:    false
		type:        _schemaDefinitions["core::option::Option<vector_core::tls::settings::TlsConfig>"]
	}
}
