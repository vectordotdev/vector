package metadata

components: _kafka: {
	features: {
		collect: from: {
			service: services.kafka
			interface: {
				socket: {
					api: {
						title: "Kafka protocol"
						url:   urls.kafka_protocol
					}
					direction: "incoming"
					port:      9093
					protocols: ["tcp"]
					ssl:       "optional"
				}
			}
		}

		send: to: {
			service: services.kafka
			interface: {
				socket: {
					api: {
						title: "Kafka protocol"
						url:   urls.kafka_protocol
					}
					direction: "outgoing"
					protocols: ["tcp"]
					ssl:       "optional"
				}
			}
		}
	}

	support: {
		requirements: []
		warnings:     []
	}

	configuration: {
		bootstrap_servers: {
			description: "A comma-separated list of host and port pairs that are the addresses of the Kafka brokers in a \"bootstrap\" Kafka cluster that a Kafka client connects to initially to bootstrap itself."
			required:    true
			type: string: {
				examples: ["10.14.22.123:9092,10.14.23.332:9092"]
			}
		}
		librdkafka_options: {
			description: "Advanced options. See [librdkafka documentation](\(urls.librdkafka_config)) for details.\n"
			required:    false
			type: object: {
				examples: [
					{
						"client.id":                "${ENV_VAR}"
						"fetch.error.backoff.ms":   "1000"
						"socket.send.buffer.bytes": "100"
					},
				]
				options: {}
			}
		}
		socket_timeout_ms: {
			description: "Default timeout for network requests.\n"
			required:    false
			type: uint: {
				default:  60000
				examples: [30000, 60000]
				unit:     "milliseconds"
			}
		}
	}

	how_it_works: {
		librdkafka: {
			title: "librdkafka"
			body: """
				The `kafka` source and sink use [`librdkafka`](\(urls.librdkafka)) under the hood. This
				is a battle-tested, high performance, and reliable library that facilitates
				communication with Kafka. As Vector produces static MUSL builds,
				this dependency is packaged with Vector, meaning you do not need to install it.
				"""
		}
		azure_event_hubs: {
			title: "Azure Event Hubs"
			body: """
				It is possible to use the `kafka` source and sink with [Azure Event Hubs](\(urls.azure_event_hubs))
				for all tiers other than the [Basic tier](\(urls.azure_event_hubs_tiers)). More details
				can be found [here](\(urls.azure_event_hubs_kafka)). To configure the source and
				sink to connect to Azure Event Hubs with a shared access key, set the following options:
				- `bootstrap_servers` - `<namespace name>.servicebus.windows.net:9093`
				- `group_id` - The consumer group. Note that if the default group (`$Default`) is used it must
				  be specified as `$$Default` to escape the `$` used for environment variables.
				- `topics` - The event hub name.
				- `sasl.enabled` - Set to `true`.
				- `sasl.mechanism` - Set to `PLAIN`.
				- `sasl.username` - Set to `$$ConnectionString` (note the double `$$`).
				- `sasl.password` - Set to the connection string. See [here](\(urls.azure_event_hubs_connection_string)).
				- `tls.enabled` - Set to `true`.
				- `tls.ca_file` - The certificate authority file.
				- `tls.verify_certificate` - Set to `true`.

				The `kafka` source can authenticate with a Microsoft Entra ID token instead of a shared
				access key, as Microsoft [recommends](\(urls.azure_event_hubs_authorization)) where possible.
				The `kafka` sink does not support this yet, so it still needs the connection string. For the
				source, keep `bootstrap_servers`, `group_id`, `topics`, `tls.ca_file`, and `tls.verify_certificate`
				from above, do not set `sasl.mechanism`, `sasl.username`, or `sasl.password`, and set these
				options:
				- `sasl.azure.token_scope` - Set to `https://<namespace name>.servicebus.windows.net/.default`.
				- `sasl.azure.auth` - The Azure credential, for example `azure_credential_kind: workload_identity`
				  on Kubernetes or `azure_credential_kind: managed_identity` on an Azure virtual machine.
				- `tls.enabled` - Set to `true`. `sasl.azure` requires it.

				`sasl.azure` enables SASL, so `sasl.enabled` can stay unset. The identity needs the
				[Azure Event Hubs Data Receiver](\(urls.azure_event_hubs_entra_id)) role on the event hub or on
				its namespace. For [workload identity](\(urls.azure_workload_identity)) on Azure Kubernetes
				Service, the pod needs the label `azure.workload.identity/use: "true"`, and its service account
				needs the annotation `azure.workload.identity/client-id` with the client ID of the identity.

				Token requests do not use the global `proxy` option. They use the `HTTPS_PROXY`, `HTTP_PROXY`,
				`ALL_PROXY`, and `NO_PROXY` environment variables. An uppercase variable takes precedence over
				its lowercase form, even when its value is empty. If a managed identity gets its tokens from the
				Azure instance metadata service, add `169.254.169.254` to `NO_PROXY`, because Azure does
				[not support](\(urls.azure_imds_proxies)) requests to that service through a proxy.
				"""
		}
	}

	telemetry: metrics: {
		kafka_queue_messages:                components.sources.internal_metrics.output.metrics.kafka_queue_messages
		kafka_queue_messages_bytes:          components.sources.internal_metrics.output.metrics.kafka_queue_messages_bytes
		kafka_requests_total:                components.sources.internal_metrics.output.metrics.kafka_requests_total
		kafka_requests_bytes_total:          components.sources.internal_metrics.output.metrics.kafka_requests_bytes_total
		kafka_responses_total:               components.sources.internal_metrics.output.metrics.kafka_responses_total
		kafka_responses_bytes_total:         components.sources.internal_metrics.output.metrics.kafka_responses_bytes_total
		kafka_produced_messages_total:       components.sources.internal_metrics.output.metrics.kafka_produced_messages_total
		kafka_produced_messages_bytes_total: components.sources.internal_metrics.output.metrics.kafka_produced_messages_bytes_total
		kafka_consumed_messages_total:       components.sources.internal_metrics.output.metrics.kafka_consumed_messages_total
		kafka_consumed_messages_bytes_total: components.sources.internal_metrics.output.metrics.kafka_consumed_messages_bytes_total
	}
}
