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
				The topic must exist before Vector writes to it. The healthcheck requires
				permission to describe the topic. It checks the supported codecs and
				verifies that an explicitly selected partition is active. It does not write
				a test message or check write permissions.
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
				Vector acknowledges a batch only after YDB confirms each message. If a
				request times out, Vector keeps the original write alive during the retry
				backoff. Each confirmed message counts as progress, even while the rest
				of its group is pending. If no confirmation arrives for a full request
				timeout, the next attempt opens a new session and resends the batch.

				Enable end-to-end acknowledgements on a source that supports retries.
				After a transient failure exhausts the sink's retries, the source can
				redeliver the batch. Permanent errors such as denied access reject it.

				YDB can confirm that a message with the same producer ID and sequence
				number was already written. Vector accepts that confirmation. It retries
				the batch if an acknowledgement is missing or ambiguous. Some messages
				may already have reached YDB when a session fails. Consumers should
				tolerate duplicates.
				"""
		}
		transport_security: {
			title: "TLS and endpoint discovery"
			body: """
				Use `grpcs://` to connect over TLS. YDB returns TLS endpoints when it
				receives a TLS discovery request. The SDK trusts the transport advertised
				for each node. A proxy that terminates TLS and forwards discovery over
				plaintext can cause subsequent connections to send credentials and events
				over plaintext. Configure the proxy to preserve TLS through to YDB.

				With `tls.ca_file`, the certificate for each endpoint must match its
				hostname, including the names returned by discovery.
				"""
		}
		authentication: {
			title: "Authentication"
			body: """
				The `auth.strategy` option selects how Vector authenticates to YDB.
				Each login attempt with `static` credentials has a 10-second timeout.
				The `environment` strategy uses anonymous access if no supported environment
				variable selects credentials. To use the VM metadata service, explicitly
				set `YDB_METADATA_CREDENTIALS=1` or choose the `metadata` strategy.
				See the [YDB authentication documentation](\(urls.ydb_auth)) for details.
				"""
		}
	}
}
