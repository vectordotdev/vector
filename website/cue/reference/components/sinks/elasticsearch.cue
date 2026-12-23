package metadata

components: sinks: elasticsearch: {
	title: "Elasticsearch"

	classes: {
		delivery:          "at_least_once"
		development:       "stable"
		egress_method:     "batch"
		service_providers: ["AWS", "Azure", "Elastic", "GCP"]
		stateful:          false
	}

	features: {
		acknowledgements: true
		auto_generated:   true
		healthcheck: enabled: true
		send: {
			batch: {
				enabled:      true
				max_bytes:    10_000_000
				timeout_secs: 1.0
			}
			compression: {
				enabled:    true
				default:    "none"
				algorithms: ["none", "gzip"]
				levels:     ["none", "fast", "default", "best", 0, 1, 2, 3, 4, 5, 6, 7, 8, 9]
			}
			encoding: {
				enabled: true
				codec: enabled: false
			}
			proxy: enabled: true
			request: {
				enabled: true
				headers: true
			}
			tls: {
				enabled:                true
				can_verify_certificate: true
				can_verify_hostname:    true
				enabled_default:        false
				enabled_by_scheme:      true
			}
			to: {
				service: services.elasticsearch

				interface: {
					socket: {
						api: {
							title: "Elasticsearch bulk API"
							url:   urls.elasticsearch_bulk
						}
						direction: "outgoing"
						protocols: ["http"]
						ssl:       "optional"
					}
				}
			}
		}
	}

	support: {
		requirements: [
			#"""
				Elasticsearch's Data streams feature requires Vector to be configured with the `create` `bulk.action`.
				This is *not* enabled by default.
				"""#,
		]
		warnings: []
	}

	configuration: generated.components.sinks.elasticsearch.configuration

	input: {
		logs: true
		metrics: {
			counter:      true
			distribution: true
			gauge:        true
			histogram:    true
			set:          true
			summary:      true
		}
		traces: false
	}

	how_it_works: {
		conflicts: {
			title: "Conflicts"
			body: """
				Vector [batches](#buffers-and-batches) data and flushes it to Elasticsearch's
				[`_bulk` API endpoint](\(urls.elasticsearch_bulk)). By default, all events are
				inserted via the `index` action, which replaces documents if an existing
				one has the same `id`. If `bulk.action` is configured with `create`, Elasticsearch
				does _not_ replace an existing document and instead returns a conflict error.
				When `bulk.action` is set to `update`, the document is updated with several constraints.
				The message must be added in `.doc` and have `.doc_as_upsert` to true.
				The `update` operation requires the `id_key` to be set, and the `encoding` field should specify `doc` and `doc_as_upsert` as values.
				"""
		}

		data_streams: {
			title: "Data streams"
			body: """
				By default, Vector uses the `index` action with Elasticsearch's Bulk API.
				To use [Data streams](\(urls.elasticsearch_data_streams)), set the `mode` to
				`data_stream`. Use the combination of `data_stream.type`, `data_stream.dataset` and
				`data_stream.namespace` instead of `index`.
				"""
		}

		distribution: {
			title: "Distribution"
			body: """
				If multiple endpoints are specified in `endpoints` option, events will be distributed among them
				according to their estimated load with failover.

				The rate limit applies to the whole sink. A fixed `request.concurrency` limits active bulk
				requests per endpoint. Setting it to `none` allows one active request per endpoint.
				Adaptive concurrency adjusts each endpoint's concurrency independently.

				With fixed concurrency, the maximum number of unfinished bulk batches per sink equals the
				per-endpoint limit multiplied by the number of configured endpoints. Each batch keeps its slot
				while waiting to retry. This limit counts batches regardless of their size in bytes.

				For example, with two endpoints and `request.concurrency: 2`, each endpoint can handle two
				requests at once. If all four batches are waiting to retry, the sink waits for one to finish
				before admitting another.

				Health of endpoints is actively monitored and if an endpoint is deemed unhealthy, Vector will stop sending events to it
				until it is healthy again. This is managed by a circuit breaker that monitors responses and triggers after a sufficient
				streak of failures. Once triggered it will enter exponential backoff loop and pass a single request in each iteration
				to test the endpoint. Once a successful response is received, the circuit breaker will reset.
				"""
		}

		partial_failures: {
			title: "Partial Failures"
			body: """
				By default, Elasticsearch allows partial bulk ingestion failures. This is typically
				due to Elasticsearch index mapping errors, where data keys aren't consistently
				typed. To change this behavior, refer to the Elasticsearch [`ignore_malformed`
				setting](\(urls.elasticsearch_ignore_malformed)).

				By default, partial failures are not retried. To enable retries, set `request_retry_partial`. Once enabled it will
				retry whole partially failed requests. As such it is advised to use `id_key` to avoid duplicates.
				"""
		}

		query_params_structure: {
			title: "Query params structure"
			body: """
				Query params can either be single key value pair or a key with multiple values

				```yaml
				sources:
					source0:
						query:
							field: value
							fruit:
								- mango
								- papaya
								- kiwi
				```
				"""
		}

		opensearch_compatibility: {
			title: "OpenSearch Compatibility"
			body: """
				This sink is fully compatible with OpenSearch, which is an open-source fork of Elasticsearch.
				Vector can connect to:

				- **Self-managed OpenSearch**: Use the same configuration as Elasticsearch with `opensearch_service_type = "managed"` (default)
				- **Amazon OpenSearch Service**: Configure AWS authentication and set `opensearch_service_type = "managed"`
				- **Amazon OpenSearch Serverless**: Set `opensearch_service_type = "serverless"` and use AWS authentication

				All Elasticsearch sink features are supported with OpenSearch, including:
				- Bulk indexing and data streams
				- Authentication (Basic, AWS)
				- TLS/SSL encryption
				- Automatic API version detection
				- Compression and custom headers

				Example configuration for OpenSearch:
				```toml
				[sinks.opensearch]
				type = "elasticsearch"
				endpoints = ["https://opensearch.example.com:9200"]
				opensearch_service_type = "managed"
				# ... other configuration options
				```
				"""
		}

		aws_authentication: components._aws.how_it_works.aws_authentication
	}
}
