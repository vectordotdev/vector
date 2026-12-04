package metadata

generated: components: sinks: prometheus_remote_write: configuration: {
	acknowledgements: {
		description: """
			Controls how acknowledgements are handled for this sink.

			See [End-to-end Acknowledgements][e2e_acks] for more information on how event acknowledgement is handled.

			[e2e_acks]: https://vector.dev/docs/architecture/end-to-end-acknowledgements/
			"""
		required: false
		type:     _schemaDefinitions["bool_or_struct::vector_core::config::AcknowledgementsConfig"]
	}
	auth: {
		description: "Authentication strategies."
		required:    false
		type: object: options: {
			access_key_id: {
				description:   "The AWS access key ID."
				relevant_when: #"strategy = "aws""#
				required:      true
				type: string: examples: ["AKIAIOSFODNN7EXAMPLE"]
			}
			assume_role: {
				description: """
					The ARN of an [IAM role][iam_role] to assume.

					[iam_role]: https://docs.aws.amazon.com/IAM/latest/UserGuide/id_roles.html
					"""
				relevant_when: #"strategy = "aws""#
				required:      true
				type: string: examples: ["arn:aws:iam::123456789098:role/my_role"]
			}
			audience: {
				description: """
					The audience to request from the authorization server.

					Vector sends this value as the `audience` parameter of the token request. Some
					authorization servers reject a token request without it.
					"""
				relevant_when: #"strategy = "oauth2""#
				required:      false
				type: string: examples: ["${AUDIENCE}"]
			}
			client_id: {
				description:   "The client identifier from the authorization server."
				relevant_when: #"strategy = "oauth2""#
				required:      true
				type: string: examples: ["${CLIENT_ID}"]
			}
			client_secret: {
				description: """
					The client secret.

					When this field is set, Vector authenticates to the token endpoint with HTTP Basic
					authentication (RFC 6749, section 2.3.1). When this field is unset, Vector authenticates to
					the token endpoint with a client certificate.
					"""
				relevant_when: #"strategy = "oauth2""#
				required:      false
				type: string: examples: ["${CLIENT_SECRET}"]
			}
			credentials_file: {
				description:   "Path to the credentials file."
				relevant_when: #"strategy = "aws""#
				required:      true
				type: string: examples: ["/my/aws/credentials"]
			}
			expiry_buffer_secs: {
				description: """
					The number of seconds to refresh the access token before it expires.

					When this value is equal to or larger than the access token lifetime, Vector requests a new
					access token for each request.
					"""
				relevant_when: #"strategy = "oauth2""#
				required:      false
				type: uint: {
					default: 60
					unit:    "seconds"
				}
			}
			external_id: {
				description: """
					The optional unique external ID in conjunction with role to assume.

					[external_id]: https://docs.aws.amazon.com/IAM/latest/UserGuide/id_roles_create_for-user_externalid.html
					"""
				relevant_when: #"strategy = "aws""#
				required:      false
				type: string: examples: ["randomEXAMPLEidString"]
			}
			imds: {
				description:   "Configuration for authenticating with AWS through IMDS."
				relevant_when: #"strategy = "aws""#
				required:      false
				type:          _schemaDefinitions["vector::aws::auth::ImdsAuthentication"]
			}
			load_timeout_secs: {
				description: """
					Timeout for successfully loading any credentials, in seconds.

					Relevant when the default credentials chain or `assume_role` is used.
					"""
				relevant_when: #"strategy = "aws""#
				required:      false
				type: uint: {
					examples: [30]
					unit:     "seconds"
				}
			}
			password: {
				description:   "Basic authentication password."
				relevant_when: #"strategy = "basic""#
				required:      true
				type: string: {}
			}
			profile: {
				description: """
					The credentials profile to use.

					Used to select AWS credentials from a provided credentials file.
					"""
				relevant_when: #"strategy = "aws""#
				required:      false
				type: string: {
					default:  "default"
					examples: ["develop"]
				}
			}
			region: {
				description: """
					The [AWS region][aws_region] to send STS requests to.

					If not set, this defaults to the configured region
					for the service itself.

					[aws_region]: https://docs.aws.amazon.com/general/latest/gr/rande.html#regional-endpoints
					"""
				relevant_when: #"strategy = "aws""#
				required:      false
				type: string: examples: ["us-west-2"]
			}
			resource: {
				description: """
					The resource to request from the authorization server.

					Vector sends this value as the `resource` parameter of the token request
					([RFC 8707][rfc8707]).

					[rfc8707]: https://datatracker.ietf.org/doc/html/rfc8707
					"""
				relevant_when: #"strategy = "oauth2""#
				required:      false
				type: string: examples: ["${RESOURCE}"]
			}
			scope: {
				description: """
					The scope to request from the authorization server.

					Some authorization servers require a scope. Vector sends this value as the `scope`
					parameter of the token request.
					"""
				relevant_when: #"strategy = "oauth2""#
				required:      false
				type: string: examples: ["${SCOPE}"]
			}
			secret_access_key: {
				description:   "The AWS secret access key."
				relevant_when: #"strategy = "aws""#
				required:      true
				type: string: examples: ["wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"]
			}
			session_name: {
				description: """
					The optional [RoleSessionName][role_session_name] is a unique session identifier for your assumed role.

					Should be unique per principal or reason.
					If not set, the session name is autogenerated like assume-role-provider-1736428351340

					[role_session_name]: https://docs.aws.amazon.com/STS/latest/APIReference/API_AssumeRole.html
					"""
				relevant_when: #"strategy = "aws""#
				required:      false
				type: string: examples: ["vector-indexer-role"]
			}
			session_token: {
				description: """
					The AWS session token.
					See [AWS temporary credentials](https://docs.aws.amazon.com/IAM/latest/UserGuide/id_credentials_temp_use-resources.html)
					"""
				relevant_when: #"strategy = "aws""#
				required:      false
				type: string: examples: ["AQoDYXdz...AQoDYXdz..."]
			}
			strategy: {
				description: "The authentication strategy to use."
				required:    true
				type: string: enum: {
					aws:   "Amazon Prometheus Service-specific authentication."
					basic: "HTTP Basic Authentication."
					bearer: """
						Bearer authentication.

						A bearer token (`OAuth2`, JWT, etc) is passed as-is.
						"""
					oauth2: """
						OAuth 2.0 client credentials.

						Vector requests an access token from `token_endpoint`. Vector caches the access token and
						refreshes it before it expires. Vector sends the access token as a bearer token. Set
						`client_secret` to use the standard grant. Set `tls` with a client certificate to use mutual
						TLS ([RFC 8705][rfc8705]).

						[rfc8705]: https://datatracker.ietf.org/doc/html/rfc8705
						"""
				}
			}
			timeout_secs: {
				description: """
					The time limit for a complete token request.

					A stalled authorization server cannot hold the refresh lock and block the requests of the
					sink for longer than this value. A value of `0` is rejected.
					"""
				relevant_when: #"strategy = "oauth2""#
				required:      false
				type: uint: {
					default: 10
					unit:    "seconds"
				}
			}
			tls: {
				description: """
					The TLS settings for the connection to the token endpoint.

					Set this field when the token endpoint needs different TLS settings than the sink `tls`
					field. A client certificate is an example. When this field is unset, the sink `tls` field
					applies.
					"""
				relevant_when: #"strategy = "oauth2""#
				required:      false
				type:          _schemaDefinitions["core::option::Option<vector_core::tls::settings::TlsConfig>"]
			}
			token: {
				description:   "The bearer token to send."
				relevant_when: #"strategy = "bearer""#
				required:      true
				type: string: {}
			}
			token_endpoint: {
				description: """
					The token endpoint that issues the access token.

					Vector sends the client credential to this endpoint. Use a URI with the `https` scheme
					unless the endpoint is on a trusted network.
					"""
				relevant_when: #"strategy = "oauth2""#
				required:      true
				type: string: examples: ["https://auth.example.com/oauth/token"]
			}
			user: {
				description:   "Basic authentication username."
				relevant_when: #"strategy = "basic""#
				required:      true
				type: string: {}
			}
		}
	}
	aws: {
		description: "Configuration of the region/endpoint to use when interacting with an AWS service."
		required:    false
		type:        _schemaDefinitions["core::option::Option<vector::aws::region::RegionOrEndpoint>"]
	}
	batch: {
		description: "The batch config for remote write."
		required:    false
		type: object: options: {
			aggregate: {
				description: "Whether or not to aggregate metrics within a batch."
				required:    false
				type: bool: default: true
			}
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
	buckets: {
		description: """
			Default buckets to use for aggregating [distribution][dist_metric_docs] metrics into histograms.

			[dist_metric_docs]: https://vector.dev/docs/architecture/data-model/metric/#distribution
			"""
		required: false
		type: array: {
			default: [0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0]
			items: type: float: {}
		}
	}
	compression: {
		description: """
			Compression configuration.

			All compression algorithms use the default compression level unless otherwise specified.
			"""
		required: false
		type: string: {
			default: "snappy"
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
	default_namespace: {
		description: """
			The default namespace for any metrics sent.

			This namespace is only used if a metric has no existing namespace. When a namespace is
			present, it is used as a prefix to the metric name, and separated with an underscore (`_`).

			It should follow the Prometheus [naming conventions][prom_naming_docs].

			[prom_naming_docs]: https://prometheus.io/docs/practices/naming/#metric-names
			"""
		required: false
		type: string: examples: ["service"]
	}
	endpoint: {
		description: """
			The endpoint to send data to.

			The endpoint should include the scheme and the path to write to.
			"""
		required: true
		type: string: examples: ["https://localhost:8087/api/v1/write"]
	}
	expire_metrics_secs: {
		description: """
			The amount of time, in seconds, that incremental metrics will persist in the internal metrics cache
			after having not been updated before they expire and are removed.

			If unset, sending unique incremental metrics to this sink will cause indefinite memory growth.
			"""
		required: false
		type: float: {}
	}
	quantiles: {
		description: """
			Quantiles to use for aggregating [distribution][dist_metric_docs] metrics into a summary.

			[dist_metric_docs]: https://vector.dev/docs/architecture/data-model/metric/#distribution
			"""
		required: false
		type: array: {
			default: [0.5, 0.75, 0.9, 0.95, 0.99]
			items: type: float: {}
		}
	}
	request: {
		description: "Outbound HTTP request settings for the Prometheus remote write sink."
		required:    false
		type: object: options: {
			adaptive_concurrency: {
				description: """
					Configuration of adaptive concurrency parameters.

					These parameters typically do not require changes from the default, and incorrect values can lead to meta-stable or
					unstable performance and sink behavior. Proceed with caution.
					"""
				required: false
				type:     _schemaDefinitions["vector::sinks::util::adaptive_concurrency::AdaptiveConcurrencySettings"]
			}
			concurrency: {
				description: """
					Configuration for outbound request concurrency.

					This can be set either to one of the below enum values or to a positive integer, which denotes
					a fixed concurrency limit.
					"""
				required: false
				type: {
					string: {
						default: "adaptive"
						enum: {
							adaptive: """
								Concurrency is managed by Vector's [Adaptive Request Concurrency][arc] feature.

								[arc]: https://vector.dev/docs/architecture/arc/
								"""
							none: """
								A fixed concurrency of 1.

								Only one request can be outstanding at any given time.
								"""
						}
					}
					uint: {}
				}
			}
			headers: {
				description: """
					Additional HTTP headers to add to every HTTP request.

					Values are applied verbatim; template expansion is not supported.
					"""
				required: false
				type: object: {
					examples: [{
						Accept:               "text/plain"
						"X-My-Custom-Header": "A-Value"
					}]
					options: "*": {
						description: "An HTTP request header and its static value."
						required:    true
						type: string: {}
					}
				}
			}
			rate_limit_duration_secs: {
				description: "The time window used for the `rate_limit_num` option."
				required:    false
				type: uint: {
					default: 1
					unit:    "seconds"
				}
			}
			rate_limit_num: {
				description: "The maximum number of requests allowed within the `rate_limit_duration_secs` time window."
				required:    false
				type: uint: {
					default: 9223372036854775807
					unit:    "requests"
				}
			}
			retry_attempts: {
				description: "The maximum number of retries to make for failed requests."
				required:    false
				type: uint: {
					default: 9223372036854775807
					unit:    "retries"
				}
			}
			retry_initial_backoff_secs: {
				description: """
					The amount of time to wait before attempting the first retry for a failed request.

					After the first retry has failed, the Fibonacci sequence is used to select future backoffs.
					"""
				required: false
				type: uint: {
					default: 1
					unit:    "seconds"
				}
			}
			retry_jitter_mode: {
				description: "The jitter mode to use for retry backoff behavior."
				required:    false
				type: string: {
					default: "Full"
					enum: {
						Full: """
							Full jitter.

							The random delay is anywhere from 0 up to the maximum current delay calculated by the backoff
							strategy.

							Incorporating full jitter into your backoff strategy can greatly reduce the likelihood
							of creating accidental denial of service (`DoS`) conditions against your own systems when
							many clients are recovering from a failure state.
							"""
						None: "No jitter."
					}
				}
			}
			retry_max_duration_secs: {
				description: "The maximum amount of time to wait between retries."
				required:    false
				type: uint: {
					default: 30
					unit:    "seconds"
				}
			}
			timeout_secs: {
				description: """
					The time a request can take before being aborted.

					Datadog highly recommends that you do not lower this value below the service's internal timeout, as this could
					create orphaned requests, pile on retries, and result in duplicate data downstream.
					"""
				required: false
				type: uint: {
					default: 60
					unit:    "seconds"
				}
			}
		}
	}
	retry_strategy: {
		description: """
			Configurable retry strategy for `http` based sinks.

			For more information about error responses, see [Client Error Responses][error_responses].

			[error_responses]: https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Status#client_error_responses
			"""
		required: false
		type:     _schemaDefinitions["derived::vector::sinks::util::http::RetryStrategy::64fe77681a1c274eed24cca6"]
	}
	tenant_id: {
		description: """
			The tenant ID to send.

			If set, a header named `X-Scope-OrgID` is added to outgoing requests with the value of this setting.

			This may be used by Cortex or other remote services to identify the tenant making the request.
			"""
		required: false
		type: string: {
			examples: ["my-domain"]
			syntax:   "template"
		}
	}
	tls: {
		description: "TLS configuration."
		required:    false
		type:        _schemaDefinitions["core::option::Option<vector_core::tls::settings::TlsConfig>"]
	}
}
