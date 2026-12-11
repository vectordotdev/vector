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
				The sink targets stable YDB Server releases starting with 25.1.4.18.
				It uses the native Topic API v1 (`StreamWrite` and, for the healthcheck,
				`DescribeTopic`). Configure partitioning in YDB before starting Vector.
				""",
			"""
				The topic must exist before Vector writes to it. The healthcheck describes
				the topic and requires permission to do so. Unless you require healthy
				sinks at startup, Vector can start while YDB is unavailable.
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

				The Go SDK can read both uncompressed (`raw`) and `gzip` messages without custom decoders.
				The sink sends up to 1,000 messages or 32 MiB of encoded data to the SDK at a time
				and waits for their acknowledgements before sending more. A single event larger
				than 32 MiB after encoding is rejected. Other events in the batch can still be sent.

				Specify the database in the URL path or in the `database` query parameter.
				The sink accepts endpoints such as `grpc://localhost:2136/local` or
				`grpcs://ydb.serverless.yandexcloud.net:2135/?database=/ru-central1/...`.
				"""
		}
		partitioning: {
			title: "Partitioning and ordering"
			body: """
				YDB routes messages by producer ID unless you specify a `partition_id`.
				For auto-partitioned topics, leave `partition_id` unset. After a split,
				the original partition no longer accepts writes. Producer ID routing lets
				the SDK reconnect to an active partition.

				The sink uses one write session and limits request concurrency to one even
				if you configure a higher value. The next batch waits outside the request
				timeout until the previous batch succeeds or exhausts its retries.
				A retry after a timeout keeps its original position. Redelivery after a
				session failure can still produce duplicate messages.
				"""
		}
		delivery_guarantees: {
			title: "Delivery guarantees"
			body: """
				Events are acknowledged only after YDB confirms that every message of the batch is
				written.

				If a request times out, a retry waits for the same write. When the retry budget
				is exhausted, Vector drops the request and discards any active session for that
				write. Some messages might already have reached YDB. Retrying a failed session
				can also resend a partially accepted batch. Consumers should tolerate duplicates.
				"""
		}
		authentication: {
			title: "Authentication"
			body: """
				The `auth.strategy` option selects how Vector authenticates to YDB.
				Each login attempt with `static` credentials has a 10-second timeout.
				The `environment` strategy reads the same `YDB_*_CREDENTIALS` variables as the Go SDK
				`ydb-go-sdk-auth-environ` package. See the [YDB authentication documentation](\(urls.ydb_auth))
				for details.
				"""
		}
	}
}
