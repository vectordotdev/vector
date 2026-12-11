package metadata

components: sinks: ydb_topic: {
	title: "YDB Topic"

	classes: {
		delivery:          "at_least_once"
		development:       "beta"
		egress_method:     "batch"
		service_providers: ["Yandex"]
		stateful:          false
	}

	features: {
		auto_generated:   true
		acknowledgements: true
		healthcheck: enabled: true
		send: {
			batch: {
				enabled:      true
				max_bytes:    8_388_608
				max_events:   1000
				timeout_secs: 1.0
			}
			compression: enabled: false
			encoding: {
				enabled: true
				codec: {
					enabled: true
					enum:    ["json", "text"]
				}
			}
			request: {
				enabled: true
				headers: false
			}
			tls: enabled: false
			to: {
				service: services.ydb
				interface: {
					socket: {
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
			"""
				The topic must exist before Vector starts writing to it. The healthcheck
				fails if the topic cannot be described. Vector starts even if YDB is
				unreachable and connects on the first write.
				""",
		]
		warnings: []
	}

	configuration: generated.components.sinks.ydb_topic.configuration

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
		protocol: {
			title: "Topic API and Go SDK compatibility"
			body: """
				The sink writes to [YDB topics](\(urls.ydb_topics)) through the native Topic API
				(`StreamWrite`), the same protocol that the [YDB Go SDK](\(urls.ydb_go_sdk)) uses.
				Each event is encoded with the configured `encoding` and written as a single topic message,
				so it can be consumed by `ydb-go-sdk` readers (`topicreader`) as well as any other YDB SDK.

				Messages are compressed with the `raw` or `gzip` topic codecs only. Both are decoded by the
				Go SDK out of the box, without registering custom decoders.

				The `endpoint` option accepts the same connection string format as the Go SDK's
				`ydb.Open`, for example `grpc://localhost:2136/local` or
				`grpcs://ydb.serverless.yandexcloud.net:2135/?database=/ru-central1/...`.
				"""
		}
		partitioning: {
			title: "Partitioning and ordering"
			body: """
				YDB routes messages by producer ID unless you specify a `partition_id`.
				The sink enqueues batches in input order within a write session. A later batch
				can reach YDB first if an earlier batch needs to be retried in a new session.
				Set `request.concurrency` to `none` to send one batch at a time.
				"""
		}
		delivery_guarantees: {
			title: "Delivery guarantees"
			body: """
				Events are acknowledged only after YDB confirms that every message of the batch is
				written.

				If a request times out while the writer is still active, the retry waits for the
				original acknowledgements. If the write session fails, the sink can resend a batch
				that YDB has already partially accepted. Consumers should tolerate duplicate messages.
				"""
		}
		authentication: {
			title: "Authentication"
			body: """
				The `auth.strategy` option selects how Vector authenticates to YDB. The `environment`
				strategy reads the same `YDB_*_CREDENTIALS` environment variables as the Go SDK
				`ydb-go-sdk-auth-environ` package. See the [YDB authentication documentation](\(urls.ydb_auth))
				for details.
				"""
		}
	}
}
