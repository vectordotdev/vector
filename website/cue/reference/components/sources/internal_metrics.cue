package metadata

components: sources: internal_metrics: {
	title: "Internal Metrics"

	description: """
		Exposes Vector's own internal metrics, allowing you to collect, process,
		and route Vector's internal metrics just like other metrics.
		"""

	classes: {
		delivery:         "at_least_once"
		deployment_roles: ["aggregator", "daemon", "sidecar"]
		development:      "stable"
		egress_method:    "batch"
		stateful:         false
	}

	features: {
		acknowledgements: false
		collect: {
			checkpoint: enabled: false
			from: service:       services.vector
		}
		multiline: enabled: false
	}

	support: {
		requirements: []
		warnings:     []
	}

	installation: {
		platform_name: null
	}

	configuration: generated.components.sources.internal_metrics.configuration

	output: metrics: {
		// Default internal metrics tags
		_internal_metrics_tags: {
			pid: {
				description: "The process ID of the Vector instance."
				required:    false
				examples:    ["4232"]
			}
			host: {
				description: "The hostname of the system Vector is running on."
				required:    false
				examples:    [_values.local_host]
			}
		}

		// Instance-level "process" metrics
		active_endpoints: {
			description:       "The number of active endpoints this component is sending data to."
			type:              "gauge"
			default_namespace: "vector"
			tags:              _component_tags
		}
		active_clients: {
			description:       "Number of clients attached to a component."
			type:              "gauge"
			default_namespace: "vector"
			tags:              _component_tags
		}
		component_request_active: {
			description:       "The number of requests currently being processed by this component."
			type:              "gauge"
			default_namespace: "vector"
			tags:              _component_tags
		}
		component_request_concurrency_limit: {
			description:       "The maximum number of requests that can be processed concurrently by this component. The OpenTelemetry source emits this metric only when `max_concurrent_requests` is configured."
			type:              "gauge"
			default_namespace: "vector"
			tags:              _component_tags
		}
		component_connections: {
			description: """
				A connection between two components in the running topology. One series with a value
				of `1` is emitted per connection on every scrape, derived from the currently loaded
				configuration, so series appear and disappear as the topology is reloaded. Join this
				metric with the per-component metrics, such as `component_sent_events_total`, to
				visualize the topology together with its throughput.
				"""
			type:              "gauge"
			default_namespace: "vector"
			tags: _internal_metrics_tags & {
				from_component_id: {
					description: "The ID of the upstream component."
					required:    true
					examples: ["my_source"]
				}
				from_component_kind: {
					description: "The kind of the upstream component."
					required:    true
					enum:        _component_kind.enum
				}
				from_component_type: {
					description: "The type of the upstream component."
					required:    true
					examples: ["file", "route"]
				}
				from_output: {
					description: "The named output of the upstream component the connection reads from. Not set for the default output."
					required:    false
					examples: ["errors", "route_a"]
				}
				to_component_id: {
					description: "The ID of the downstream component."
					required:    true
					examples: ["my_sink"]
				}
				to_component_kind: {
					description: "The kind of the downstream component."
					required:    true
					enum:        _component_kind.enum
				}
				to_component_type: {
					description: "The type of the downstream component."
					required:    true
					examples: ["remap", "console"]
				}
			}
		}
		aggregate_events_recorded_total: {
			description:       "The number of events recorded by the aggregate transform."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		aggregate_failed_updates_total: {
			description:       "The number of failed metric updates, `incremental` adds, encountered by the aggregate transform."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		aggregate_flushes_total: {
			description:       "The number of flushes done by the aggregate transform."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		api_started_total: {
			description:       "The number of times the Vector API has been started."
			type:              "counter"
			default_namespace: "vector"
			tags:              _internal_metrics_tags
		}
		component_timed_out_events_total: {
			description:       "The total number of events for which this source responded with a timeout error."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		component_timed_out_requests_total: {
			description:       "The total number of requests for which this source responded with a timeout error. The OpenTelemetry source emits this metric only when `request_timeout_secs` is configured."
			type:              "counter"
			default_namespace: "vector"
			tags:              _request_tags
		}
		component_load_shed_requests_total: {
			description:       "The total number of requests rejected because the component's request concurrency limit was reached. The OpenTelemetry source emits this metric only when `max_concurrent_requests` is configured."
			type:              "counter"
			default_namespace: "vector"
			tags:              _request_tags
		}
		connection_established_total: {
			description:       "The total number of times a connection has been established."
			type:              "counter"
			default_namespace: "vector"
			tags:              _internal_metrics_tags
		}
		connection_send_errors_total: {
			description:        "The total number of errors sending data via the connection."
			type:               "counter"
			default_namespace:  "vector"
			tags:               _internal_metrics_tags
			deprecated:         true
			deprecated_message: "This metric has been deprecated in favor of [`component_errors_total`](#component_errors_total)."
		}
		connection_shutdown_total: {
			description:       "The total number of times the connection has been shut down."
			type:              "counter"
			default_namespace: "vector"
			tags:              _internal_metrics_tags
		}
		quit_total: {
			description:       "The total number of times the Vector instance has quit."
			type:              "counter"
			default_namespace: "vector"
			tags:              _internal_metrics_tags
		}
		reloaded_total: {
			description:       "The total number of times the Vector instance has been reloaded."
			type:              "counter"
			default_namespace: "vector"
			tags:              _internal_metrics_tags
		}
		started_total: {
			description:       "The total number of times the Vector instance has been started."
			type:              "counter"
			default_namespace: "vector"
			tags:              _internal_metrics_tags
		}
		stopped_total: {
			description:       "The total number of times the Vector instance has been stopped."
			type:              "counter"
			default_namespace: "vector"
			tags: _internal_metrics_tags & {
				reason: {
					description: "The reason for the shutdown, or `none` if no error triggered it."
					required:    true
					enum: {
						"none":                     "No error triggered the shutdown, such as after a shutdown signal or after all sources finish."
						"api_failed":               "The API failed to start."
						"reload_failed_to_restore": "A reload failed, and Vector couldn't restore the previous configuration."
						"source_aborted":           "A source task stopped unexpectedly during execution."
						"transform_aborted":        "A transform task stopped unexpectedly during execution."
						"sink_aborted":             "A sink task stopped unexpectedly during execution."
					}
				}
			}
		}

		// Metrics emitted by one or more components
		// Reusable metric definitions
		adaptive_concurrency_averaged_rtt: {
			description:       "The average round-trip time (RTT) for the current window."
			type:              "histogram"
			default_namespace: "vector"
			tags:              _component_tags
		}
		adaptive_concurrency_in_flight: {
			description:       "The number of outbound requests currently awaiting a response."
			type:              "histogram"
			default_namespace: "vector"
			tags:              _component_tags
		}
		adaptive_concurrency_limit: {
			description:       "The concurrency limit that the adaptive concurrency feature has decided on for this current window."
			type:              "histogram"
			default_namespace: "vector"
			tags:              _component_tags
		}
		adaptive_concurrency_observed_rtt: {
			description:       "The observed round-trip time (RTT) for requests."
			type:              "histogram"
			default_namespace: "vector"
			tags:              _component_tags
		}
		adaptive_concurrency_back_pressure: {
			description:       "A histogram of whether back-pressure was applied during the current window."
			type:              "histogram"
			default_namespace: "vector"
			tags:              _component_tags
		}
		adaptive_concurrency_past_rtt_mean: {
			description:       "The mean round-trip time (RTT) from the past window."
			type:              "histogram"
			default_namespace: "vector"
			tags:              _component_tags
		}
		adaptive_concurrency_reached_limit: {
			description:       "A histogram of whether the concurrency limit was reached during the current window."
			type:              "histogram"
			default_namespace: "vector"
			tags:              _component_tags
		}
		checkpoints_total: {
			description:       "The total number of files checkpointed."
			type:              "counter"
			default_namespace: "vector"
			tags:              _internal_metrics_tags
		}
		checksum_errors_total: {
			description:       "The total number of errors identifying files via checksum."
			type:              "counter"
			default_namespace: "vector"
			tags: _internal_metrics_tags & {
				file: _file
			}
		}
		collect_completed_total: {
			description:       "The total number of metrics collections completed for this component."
			type:              "counter"
			default_namespace: "vector"
			tags:              _internal_metrics_tags
		}
		collect_duration_seconds: {
			description:       "The duration spent collecting of metrics for this component."
			type:              "histogram"
			default_namespace: "vector"
			tags:              _internal_metrics_tags
		}
		command_executed_total: {
			description:       "The total number of times a command has been executed."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		command_execution_duration_seconds: {
			description:       "The command execution duration in seconds."
			type:              "histogram"
			default_namespace: "vector"
			tags:              _component_tags
		}
		container_processed_events_total: {
			description:       "The total number of container events processed."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		containers_unwatched_total: {
			description:       "The total number of times Vector stopped watching for container logs."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		containers_watched_total: {
			description:       "The total number of times Vector started watching for container logs."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		doris_bytes_loaded_total: {
			description:       "The total number of bytes loaded into Doris."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		doris_rows_filtered_total: {
			description:       "The total number of rows filtered by Doris during stream load."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		doris_rows_loaded_total: {
			description:       "The total number of rows successfully loaded into Doris."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		k8s_format_picker_edge_cases_total: {
			description:       "The total number of edge cases encountered while picking format of the Kubernetes log message."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		k8s_docker_format_parse_failures_total: {
			description:       "The total number of failures to parse a message as a JSON object."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		k8s_event_namespace_annotation_failures_total: {
			description:       "The total number of failures to annotate a Kubernetes event with namespace metadata."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		k8s_event_node_annotation_failures_total: {
			description:       "The total number of failures to annotate a Kubernetes event with node metadata."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		events_discarded_total: {
			description:       "The total number of events discarded by this component."
			type:              "counter"
			default_namespace: "vector"
			tags: _internal_metrics_tags & {
				reason: _reason
			}
		}
		component_latency_seconds: {
			description: """
				The elapsed time, in fractional seconds, that an event spends in a single transform.

				This includes both the time spent queued in the transform’s input buffer and the time spent executing the transform itself.
				"""
			type:              "histogram"
			default_namespace: "vector"
			tags:              _internal_metrics_tags
		}
		component_latency_mean_seconds: {
			description: """
				The mean elapsed time, in fractional seconds, that an event spends in a single transform.

				This includes both the time spent queued in the transform’s input buffer and the time spent executing the transform itself.

				This value is smoothed over time using an exponentially weighted moving average (EWMA).
				"""
			type:              "gauge"
			default_namespace: "vector"
			tags:              _internal_metrics_tags
		}
		buffer_size_bytes: {
			description:       "The number of bytes currently in the buffer."
			type:              "gauge"
			default_namespace: "vector"
			tags:              _buffer_tags
		}
		buffer_size_events: {
			description:       "The number of events currently in the buffer."
			type:              "gauge"
			default_namespace: "vector"
			tags:              _buffer_tags
		}
		buffer_discarded_events_total: {
			description:       "The number of events dropped by this non-blocking buffer."
			type:              "counter"
			default_namespace: "vector"
			tags: _buffer_tags & {
				intentional: {
					description: "True if the events were discarded intentionally, like a `filter` transform, or false if due to an error."
					required:    true
				}
			}
		}
		buffer_discarded_bytes_total: {
			description:       "The number of bytes dropped by this non-blocking buffer."
			type:              "counter"
			default_namespace: "vector"
			tags: _buffer_tags & {
				intentional: {
					description: "True if the events were discarded intentionally, like a `filter` transform, or false if due to an error."
					required:    true
				}
			}
		}
		buffer_errors_total: {
			description:       "The total number of errors encountered by this buffer."
			type:              "counter"
			default_namespace: "vector"
			tags: _component_tags & {
				error_code: _buffer_error_code
				error_type: _error_type
				stage:      _stage
			}
		}
		buffer_received_bytes_total: {
			description:       "The number of bytes received by this buffer."
			type:              "counter"
			default_namespace: "vector"
			tags:              _buffer_tags
		}
		buffer_received_events_total: {
			description:       "The number of events received by this buffer."
			type:              "counter"
			default_namespace: "vector"
			tags:              _buffer_tags
		}
		buffer_send_duration_seconds: {
			description:       "The duration spent sending a payload to this buffer."
			type:              "histogram"
			default_namespace: "vector"
			tags: _component_tags & {
				stage: _buffer_stage
			}
		}
		buffer_sent_bytes_total: {
			description:       "The number of bytes sent by this buffer."
			type:              "counter"
			default_namespace: "vector"
			tags:              _buffer_tags
		}
		buffer_sent_events_total: {
			description:       "The number of events sent by this buffer."
			type:              "counter"
			default_namespace: "vector"
			tags:              _buffer_tags
		}
		component_cpu_usage_ns_total: {
			description:       "The CPU time consumed by a component in nanoseconds. Available for transforms and sinks. Emitted only on Linux, macOS, and Windows. On Windows, the value is a rough estimate because thread CPU time is updated only at the scheduler clock tick. CPU spent on threads that third-party libraries manage on their own is not counted, notably librdkafka threads in the `kafka` sink; see the `measure_cpu_usage` option of each component for details."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		component_discarded_events_total: {
			description:       "The number of events dropped by this component."
			type:              "counter"
			default_namespace: "vector"
			tags: _component_tags & {
				intentional: {
					description: "True if the events were discarded intentionally, like a `filter` transform, or false if due to an error."
					required:    true
				}
				group: {
					description: "The group that the discarded event belonged to. This tag is included only when enabled in the component configuration, such as `internal_metrics.include_group_tag` on the `throttle` transform."
					required:    false
				}
			}
		}
		component_errors_total: {
			description:       "The total number of errors encountered by this component."
			type:              "counter"
			default_namespace: "vector"
			tags: _component_tags & {
				error_type: _error_type
				stage:      _stage
			}
		}
		component_received_bytes_total: {
			description:       string | *"The number of raw bytes accepted by this component from source origins."
			type:              "counter"
			default_namespace: "vector"
			tags:              component_received_events_total.tags
		}
		component_received_bytes: {
			description:       string | *"The size in bytes of each event received by the source."
			type:              "histogram"
			default_namespace: "vector"
			tags:              component_received_events_total.tags
		}
		component_received_events_total: {
			description: """
				The number of events accepted by this component either from tagged
				origins like file and uri, or cumulatively from other origins.
				"""
			type:              "counter"
			default_namespace: "vector"
			tags: _component_tags & {
				file: {
					description: "The file from which the data originated."
					required:    false
				}
				uri: {
					description: "The sanitized URI from which the data originated."
					required:    false
				}
				container_name: {
					description: "The name of the container from which the data originated."
					required:    false
				}
				pod_name: {
					description: "The name of the pod from which the data originated."
					required:    false
				}
				peer_addr: {
					description: "The IP from which the data originated."
					required:    false
				}
				peer_path: {
					description: "The pathname from which the data originated."
					required:    false
				}
				mode: _mode
			}
		}
		component_received_events_count: {
			description: """
				A histogram of the number of events passed in each internal batch in Vector's internal topology.

				Note that this is separate than sink-level batching. It is mostly useful for low level debugging
				performance issues in Vector due to small internal batches.
				"""
			type:              "histogram"
			default_namespace: "vector"
			tags: _component_tags & {
				file: {
					description: "The file from which the data originated."
					required:    false
				}
				uri: {
					description: "The sanitized URI from which the data originated."
					required:    false
				}
				container_name: {
					description: "The name of the container from which the data originated."
					required:    false
				}
				pod_name: {
					description: "The name of the pod from which the data originated."
					required:    false
				}
				peer_addr: {
					description: "The IP from which the data originated."
					required:    false
				}
				peer_path: {
					description: "The pathname from which the data originated."
					required:    false
				}
				mode: _mode
			}
		}
		component_received_event_bytes_total: {
			description: """
				The number of event bytes accepted by this component either from
				tagged origins like file and uri, or cumulatively from other origins.
				"""
			type:              "counter"
			default_namespace: "vector"
			tags:              component_received_events_total.tags
		}
		component_sent_bytes_total: {
			description:       "The number of raw bytes sent by this component to destination sinks."
			type:              "counter"
			default_namespace: "vector"
			tags: _component_tags & {
				endpoint: {
					description: "The endpoint to which the bytes were sent. For HTTP, this will be the host and path only, excluding the query string."
					required:    false
				}
				file: {
					description: "The absolute path of the destination file."
					required:    false
				}
				protocol: {
					description: "The protocol used to send the bytes."
					required:    true
				}
				region: {
					description: "The AWS region name to which the bytes were sent. In some configurations, this may be a literal hostname."
					required:    false
				}
			}
		}
		component_sent_events_total: {
			description:       "The total number of events emitted by this component."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags & {output: _output}
		}
		component_sent_event_bytes_total: {
			description:       "The total number of event bytes emitted by this component."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags & {output: _output}
		}
		datadog_logs_reserved_attribute_conflicts_total: {
			description:       "The total number of conflicts encountered when relocating fields with semantic meaning to a Datadog reserved attribute."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags & {meaning: _meaning}
		}
		internal_metrics_cardinality: {
			description:       "The total number of metrics emitted from the internal metrics registry."
			type:              "gauge"
			default_namespace: "vector"
			tags:              {}
		}
		kafka_queue_messages: {
			description:       "Current number of messages in producer queues."
			type:              "gauge"
			default_namespace: "vector"
			tags:              _component_tags
		}
		kafka_queue_messages_bytes: {
			description:       "Current total size of messages in producer queues."
			type:              "gauge"
			default_namespace: "vector"
			tags:              _component_tags
		}
		kafka_requests_total: {
			description:       "Total number of requests sent to Kafka brokers."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		kafka_requests_bytes_total: {
			description:       "Total number of bytes transmitted to Kafka brokers."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		kafka_responses_total: {
			description:       "Total number of responses received from Kafka brokers."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		kafka_responses_bytes_total: {
			description:       "Total number of bytes received from Kafka brokers."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		kafka_produced_messages_total: {
			description:       "Total number of messages transmitted (produced) to Kafka brokers."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		kafka_produced_messages_bytes_total: {
			description:       "Total number of message bytes (including framing, such as per-Message framing and MessageSet/batch framing) transmitted to Kafka brokers."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		kafka_consumed_messages_total: {
			description:       "Total number of messages consumed, not including ignored messages (due to offset, etc), from Kafka brokers."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		kafka_consumed_messages_bytes_total: {
			description:       "Total number of message bytes (including framing) received from Kafka brokers."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		kafka_consumer_lag: {
			description:       "The Kafka consumer lag."
			type:              "gauge"
			default_namespace: "vector"
			tags: _component_tags & {
				topic_id: {
					description: "The Kafka topic id."
					required:    true
				}
				partition_id: {
					description: "The Kafka partition id."
					required:    true
				}
			}
		}
		files_added_total: {
			description:       "The total number of files Vector has found to watch."
			type:              "counter"
			default_namespace: "vector"
			tags: _internal_metrics_tags & {
				file: _file
			}
		}
		files_deleted_total: {
			description:       "The total number of files deleted."
			type:              "counter"
			default_namespace: "vector"
			tags: _internal_metrics_tags & {
				file: _file
			}
		}
		files_resumed_total: {
			description:       "The total number of times Vector has resumed watching a file."
			type:              "counter"
			default_namespace: "vector"
			tags: _internal_metrics_tags & {
				file: _file
			}
		}
		files_unwatched_total: {
			description:       "The total number of times Vector has stopped watching a file, regardless of whether the unread-byte count is known. Emitted by the `file` and `kubernetes_logs` sources."
			type:              "counter"
			default_namespace: "vector"
			tags: _component_tags & {
				file: {
					description: "The path of the file Vector stopped watching. Included when `internal_metrics.include_file_tag` is enabled."
					required:    false
				}
				reached_eof: {
					description: "Whether the reader had reached the end of the file when Vector stopped watching it. This does not indicate whether the unread-byte count is known."
					required:    true
					enum: {
						"true":  "The reader had reached the end of the file."
						"false": "The reader had not reached the end of the file."
					}
				}
			}
		}
		files_unwatched_bytes_unread_total: {
			description: """
				The total known number of unread bytes remaining when the `file` or
				`kubernetes_logs` source stops watching a file. A measured zero means no
				bytes remained unread at measurement time. Unknown counts are excluded
				and increment `files_unwatched_with_unknown_bytes_total` instead.
				"""
			type:              "counter"
			default_namespace: "vector"
			tags:              files_unwatched_total.tags
		}
		files_unwatched_with_unknown_bytes_total: {
			description: """
				The total number of times the `file` or `kubernetes_logs` source stops
				watching a file whose unread-byte count cannot be determined. This
				includes metadata failures, gzipped files, and skipped gzip readers.
				The counter increments by one per unwatch event; it does not measure
				unread or lost bytes. Gzip files are not decompressed solely to calculate
				this telemetry.
				"""
			type:              "counter"
			default_namespace: "vector"
			tags:              files_unwatched_total.tags
		}
		open_files: {
			description:       "The total number of open files."
			type:              "gauge"
			default_namespace: "vector"
			tags:              _component_tags
		}
		grpc_server_messages_received_total: {
			description:       "The total number of gRPC messages received."
			type:              "counter"
			default_namespace: "vector"
			tags: _component_tags & {
				grpc_method:  _grpc_method
				grpc_service: _grpc_service
			}
		}
		grpc_server_messages_sent_total: {
			description:       "The total number of gRPC messages sent."
			type:              "counter"
			default_namespace: "vector"
			tags: _component_tags & {
				grpc_method:  _grpc_method
				grpc_service: _grpc_service
				grpc_status:  _grpc_status
			}
		}
		grpc_server_handler_duration_seconds: {
			description:       "The duration spent handling a gRPC request."
			type:              "histogram"
			default_namespace: "vector"
			tags: _component_tags & {
				grpc_method:  _grpc_method
				grpc_service: _grpc_service
				grpc_status:  _grpc_status
			}
		}
		http_client_response_rtt_seconds: {
			description:       "The round-trip time (RTT) of HTTP requests, tagged with the response code."
			type:              "histogram"
			default_namespace: "vector"
			tags: _component_tags & {
				status: _status
			}
		}
		http_client_requests_sent_total: {
			description:       "The total number of sent HTTP requests, tagged with the request method."
			type:              "counter"
			default_namespace: "vector"
			tags: _component_tags & {
				method: _method
			}
		}
		http_client_responses_total: {
			description:       "The total number of HTTP requests, tagged with the response code."
			type:              "counter"
			default_namespace: "vector"
			tags: _component_tags & {
				status: _status
			}
		}
		http_client_rtt_seconds: {
			description:       "The round-trip time (RTT) of HTTP requests."
			type:              "histogram"
			default_namespace: "vector"
			tags:              _component_tags
		}
		http_client_errors_total: {
			description:       "The total number of HTTP request errors."
			type:              "counter"
			default_namespace: "vector"
			tags: _component_tags & {
				error_kind: {
					description: "The type of error returned by the HTTP client."
					required:    true
				}
			}
		}
		http_client_error_rtt_seconds: {
			description:       "The round-trip time (RTT) of failed HTTP requests."
			type:              "histogram"
			default_namespace: "vector"
			tags: _component_tags & {
				error_kind: {
					description: "The type of error returned by the HTTP client."
					required:    true
				}
			}
		}
		http_requests_total: {
			description:       "The total number of HTTP requests issued by this component."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		http_server_requests_received_total: {
			description:       "The total number of HTTP requests received."
			type:              "counter"
			default_namespace: "vector"
			tags: _component_tags & {
				method: _method
				path:   _path
			}
		}
		http_server_responses_sent_total: {
			description:       "The total number of HTTP responses sent."
			type:              "counter"
			default_namespace: "vector"
			tags: _component_tags & {
				method: _method
				path:   _path
				status: _status
			}
		}
		http_server_handler_duration_seconds: {
			description:       "The duration spent handling a HTTP request."
			type:              "histogram"
			default_namespace: "vector"
			tags: _component_tags & {
				method: _method
				path:   _path
				status: _status
			}
		}
		lua_memory_used_bytes: {
			description:       "The total memory currently being used by the Lua runtime."
			type:              "gauge"
			default_namespace: "vector"
			tags:              _internal_metrics_tags
		}
		metadata_refresh_failed_total: {
			description:        "The total number of failed efforts to refresh AWS EC2 metadata."
			type:               "counter"
			default_namespace:  "vector"
			tags:               _component_tags
			deprecated:         true
			deprecated_message: "This metric has been deprecated in favor of [`component_errors_total`](#component_errors_total)."
		}
		metadata_refresh_successful_total: {
			description:       "The total number of AWS EC2 metadata refreshes."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		open_connections: {
			description:       "The number of current open connections to Vector."
			type:              "gauge"
			default_namespace: "vector"
			tags:              _internal_metrics_tags
		}
		prometheus_kubernetes_service_discovery_targets_discovered: {
			description:       "The number of scrape targets that the `prometheus_scrape` source currently discovers from Kubernetes Pods."
			type:              "gauge"
			default_namespace: "vector"
			tags:              _component_tags
		}
		source_lag_time_seconds: {
			description:       "The difference between the timestamp recorded in each event and the time when it was ingested, expressed as fractional seconds."
			type:              "histogram"
			default_namespace: "vector"
			tags:              _component_tags
		}
		source_send_batch_latency_seconds: {
			description:       "The time elapsed blocking on the downstream channel to accept an entire batch of events received at the source"
			type:              "histogram"
			default_namespace: "vector"
			tags:              _component_tags
		}
		source_send_latency_seconds: {
			description:       "The time elapsed blocking on the downstream channel to accept a single chunk from a batch of events received at the source"
			type:              "histogram"
			default_namespace: "vector"
			tags:              _component_tags
		}
		source_buffer_max_size_bytes: {
			description:       "The maximum number of bytes the source buffer can hold. The outputs of the source send data to this buffer."
			type:              "gauge"
			default_namespace: "vector"
			tags: _component_tags & {
				output: _output
			}
		}
		source_buffer_max_size_events: {
			description:       "The maximum number of events the source buffer can hold. The outputs of the source send data to this buffer."
			type:              "gauge"
			default_namespace: "vector"
			tags: _component_tags & {
				output: _output
			}
		}
		source_buffer_utilization: {
			description:       "The utilization level of the source buffer. The outputs of the source send data to this buffer."
			type:              "histogram"
			default_namespace: "vector"
			tags: _component_tags & {
				output: _output
			}
		}
		source_buffer_utilization_level: {
			description:       "The current utilization level of the source buffer. The outputs of the source send data to this buffer."
			type:              "gauge"
			default_namespace: "vector"
			tags: _component_tags & {
				output: _output
			}
		}
		source_buffer_utilization_mean: {
			description:       "The mean utilization level of the source buffer. The outputs of the source send data to this buffer. The mean utilization is smoothed over time using an exponentially weighted moving average (EWMA)."
			type:              "gauge"
			default_namespace: "vector"
			tags: _component_tags & {
				output: _output
			}
		}
		splunk_pending_acks: {
			description:       "The number of outstanding Splunk HEC indexer acknowledgement acks."
			type:              "gauge"
			default_namespace: "vector"
			tags:              _component_tags
		}
		s3_object_processing_failed_duration_seconds: {
			description:       "The time taken to process an S3 object that failed, in seconds."
			type:              "histogram"
			default_namespace: "vector"
			tags: _component_tags & {
				bucket: {
					description: "The name of the S3 bucket."
					required:    true
				}
			}
		}
		s3_object_processing_succeeded_duration_seconds: {
			description:       "The time taken to process an S3 object that succeeded, in seconds."
			type:              "histogram"
			default_namespace: "vector"
			tags: _component_tags & {
				bucket: {
					description: "The name of the S3 bucket."
					required:    true
				}
			}
		}
		sqs_message_defer_succeeded_total: {
			description:       "The total number of SQS messages successfully deferred."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		sqs_message_delete_succeeded_total: {
			description:       "The total number of successful deletions of SQS messages."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		sqs_message_processing_succeeded_total: {
			description:       "The total number of SQS messages successfully processed."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		sqs_message_receive_succeeded_total: {
			description:       "The total number of times successfully receiving SQS messages."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		sqs_message_received_messages_total: {
			description:       "The total number of received SQS messages."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		sqs_s3_event_record_ignored_total: {
			description:       "The total number of times an S3 record in an SQS message was ignored (for an event that was not `ObjectCreated`)."
			type:              "counter"
			default_namespace: "vector"

			tags: _component_tags & {
				ignore_type: {
					description: "The reason for ignoring the S3 record"
					required:    true
					enum: {
						"invalid_event_kind": "The kind of invalid event."
					}
				}
			}
		}
		stale_events_flushed_total: {
			description:       "The number of stale events that Vector has flushed."
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}
		tag_value_limit_exceeded_total: {
			description: """
				The total number of events discarded because the tag has been rejected after
				hitting the configured `value_limit`. When `internal_metrics.include_extended_tags`
				is enabled in the `tag_cardinality_limit` transform, this metric includes
				`metric_name` and `tag_key` labels. By default, this metric has no labels to
				keep cardinality low.
				"""
			type:              "counter"
			default_namespace: "vector"
			tags: _component_tags & {
				metric_name: {
					description: """
						The name of the metric whose tag value limit was exceeded.
						Only present when `internal_metrics.include_extended_tags` is enabled.
						"""
					required: false
				}
				tag_key: {
					description: """
						The key of the tag whose value limit was exceeded.
						Only present when `internal_metrics.include_extended_tags` is enabled.
						"""
					required: false
				}
			}
		}
		transform_buffer_max_size_bytes: {
			description:       "The maximum number of bytes the buffer that feeds into a transform can hold."
			type:              "gauge"
			default_namespace: "vector"
			tags:              _component_tags
		}
		transform_buffer_max_size_events: {
			description:       "The maximum number of events the buffer that feeds into a transform can hold."
			type:              "gauge"
			default_namespace: "vector"
			tags:              _component_tags
		}
		transform_buffer_utilization: {
			description:       "The utilization level of the buffer that feeds into a transform."
			type:              "histogram"
			default_namespace: "vector"
			tags:              _component_tags
		}
		transform_buffer_utilization_level: {
			description:       "The current utilization level of the buffer that feeds into a transform."
			type:              "gauge"
			default_namespace: "vector"
			tags:              _component_tags
		}
		transform_buffer_utilization_mean: {
			description:       "The mean utilization level of the buffer that feeds into a transform. This value is smoothed over time using an exponentially weighted moving average (EWMA)."
			type:              "gauge"
			default_namespace: "vector"
			tags:              _component_tags
		}
		uptime_seconds: {
			description:       "The total number of seconds the Vector instance has been up."
			type:              "gauge"
			default_namespace: "vector"
			tags:              _internal_metrics_tags
		}
		utilization: {
			description:       "A ratio from 0 to 1 of the load on a component. A value of 0 would indicate a completely idle component that is simply waiting for input. A value of 1 would indicate a that is never idle. This value is updated every 5 seconds."
			type:              "gauge"
			default_namespace: "vector"
			tags:              _component_tags
		}
		build_info: {
			description:       "Has a fixed value of 1.0. Contains build information such as Rust and Vector versions."
			type:              "gauge"
			default_namespace: "vector"
			tags: _internal_metrics_tags & {
				debug: {
					description: "Whether this is a debug build of Vector"
					required:    true
				}
				version: {
					description: "Vector version."
					required:    true
				}
				rust_version: {
					description: "The Rust version from the package manifest."
					required:    true
				}
				arch: {
					description: "The target architecture being compiled for. (e.g. x86_64)"
					required:    true
				}
				revision: {
					description: "Revision identifier, related to versioned releases."
					required:    true
				}
			}
		}
		value_limit_reached_total: {
			description: """
				The total number of times new values for a key have been rejected because the
				value limit has been reached.
				"""
			type:              "counter"
			default_namespace: "vector"
			tags:              _component_tags
		}

		// Windows metrics
		windows_service_install_total: {
			description: """
				The total number of times the Windows service has been installed.
				"""
			type:              "counter"
			default_namespace: "vector"
			tags:              _internal_metrics_tags
		}
		windows_service_restart_total: {
			description: """
				The total number of times the Windows service has been restarted.
				"""
			type:              "counter"
			default_namespace: "vector"
			tags:              _internal_metrics_tags
		}
		windows_service_start_total: {
			description: """
				The total number of times the Windows service has been started.
				"""
			type:              "counter"
			default_namespace: "vector"
			tags:              _internal_metrics_tags
		}
		windows_service_stop_total: {
			description: """
				The total number of times the Windows service has been stopped.
				"""
			type:              "counter"
			default_namespace: "vector"
			tags:              _internal_metrics_tags
		}
		windows_service_uninstall_total: {
			description: """
				The total number of times the Windows service has been uninstalled.
				"""
			type:              "counter"
			default_namespace: "vector"
			tags:              _internal_metrics_tags
		}

		// Helpful tag groupings
		_component_tags: _internal_metrics_tags & {
			component_kind: _component_kind
			component_id:   _component_id
			component_type: _component_type
		}
		_request_tags: _component_tags & {
			protocol: {
				description: "The protocol used to receive the request."
				required:    false
				enum: {
					"grpc": "gRPC"
					"http": "HTTP"
				}
			}
		}

		// All available tags
		_collector: {
			description: "Which collector this metric comes from."
			required:    true
		}
		_component_kind: {
			description: "The Vector component kind."
			required:    true
			enum: {
				"sink":      "Vector sink components"
				"source":    "Vector source components"
				"transform": "Vector transform components"
			}
		}
		_component_id: {
			description: "The Vector component ID."
			required:    true
			examples:    ["my_source", "my_sink"]
		}
		_component_type: {
			description: "The Vector component type."
			required:    true
			examples:    ["file", "http", "honeycomb", "splunk_hec"]
		}
		_buffer_tags: _component_tags & {
			buffer_id: _buffer_id
			stage:     _buffer_stage
		}
		_buffer_id: {
			description: "The unique identifier of the buffer."
			required:    true
		}
		_buffer_error_code: {
			description: "The specific error code emitted for a buffer read failure."
			required:    true
			enum: {
				"deser_failed":                "The buffer record could not be deserialized."
				"checksum_mismatch":           "The buffer record checksum did not match the expected value."
				"decode_failed":               "The buffer record could not be decoded."
				"incompatible_record_version": "The buffer record version is incompatible with this reader."
				"partial_write":               "The buffer contained a partially written record."
			}
		}
		_buffer_stage: {
			description: "The numbered stage within the buffer pipeline."
			required:    true
		}
		_endpoint: {
			description: "The absolute path of originating file."
			required:    true
			examples:    ["http://localhost:8080/server-status?auto"]
		}
		_error_type: {
			description: "The type of the error"
			required:    true
			enum: {
				"acknowledgements_failed":     "The acknowledgement operation failed."
				"delete_failed":               "The file deletion failed."
				"encode_failed":               "The encode operation failed."
				"field_missing":               "The event field was missing."
				"glob_failed":                 "The glob pattern match operation failed."
				"http_error":                  "The HTTP request resulted in an error code."
				"invalid_metric":              "The metric was invalid."
				"kafka_offset_update":         "The consumer offset update failed."
				"kafka_read":                  "The message from Kafka was invalid."
				"mapping_failed":              "The mapping failed."
				"match_failed":                "The match operation failed."
				"out_of_order":                "The event was out of order."
				"parse_failed":                "The parsing operation failed."
				"reader_failed":               "The buffer reader failed."
				"read_failed":                 "The file read operation failed."
				"render_error":                "The rendering operation failed."
				"stream_closed":               "The downstream was closed, forwarding the event(s) failed."
				"type_conversion_failed":      "The type conversion operating failed."
				"type_field_does_not_exist":   "The type field does not exist."
				"type_ip_address_parse_error": "The IP address did not parse."
				"unlabeled_event":             "The event was not labeled."
				"value_invalid":               "The value was invalid."
				"watch_failed":                "The file watch operation failed."
				"write_failed":                "The file write operation failed."
			}
		}
		_file: {
			description: "The file that produced the error"
			required:    false
		}
		_grpc_method: {
			description: "The name of the method called on the gRPC service."
			required:    true
		}
		_grpc_service: {
			description: "The gRPC service name."
			required:    true
		}
		_grpc_status: {
			description: "The human-readable [gRPC status code](\(urls.grpc_status_code))."
			required:    true
		}
		_host: {
			description: "The hostname of the originating system."
			required:    true
			examples:    [_values.local_host]
		}
		_meaning: {
			description: "The semantic meaning."
			required:    true
			enum: {
				service:   "The service typically represents the application that generated the event."
				message:   "The main text message of the event."
				timestamp: "The main timestamp of the event."
				host:      "The hostname of the machine where the event was generated."
				tags:      "The tags of an event, generally a key-value paired list."
				source:    "The source of the event."
				severity:  "The severity of the event."
				trace_id:  "The Id of the trace associated to the event."
			}
		}
		_mode: {
			description: "The connection mode used by the component."
			required:    false
			enum: {
				udp:  "User Datagram Protocol"
				tcp:  "Transmission Control Protocol"
				unix: "Unix domain socket"
			}
		}
		_output: {
			description: "The specific output of the component."
			required:    false
		}
		_stage: {
			description: "The stage within the component at which the error occurred."
			required:    true
			enum: {
				receiving:  "While receiving data."
				processing: "While processing data within the component."
				sending:    "While sending data."
			}
		}
		_status: {
			description: "The HTTP status code of the request."
			required:    false
		}
		_method: {
			description: "The HTTP method of the request."
			required:    false
		}
		_path: {
			description: "The path that produced the error."
			required:    true
		}
		_reason: {
			description: "The type of the error"
			required:    true
			enum: {
				"out_of_order": "The event was out of order."
				"oversized":    "The event was too large."
			}
		}
	}

	how_it_works: {
		unique_series: {
			title: "Sending metrics from multiple Vector instances"
			body: """
				When sending `internal_metrics` from multiple Vector instances
				to the same destination, you will typically want to tag the
				metrics with a tag that is unique to the Vector instance sending
				the metrics to avoid the metric series conflicting. The
				`tags.host_key` option can be used for this, but you can also
				use a subsequent `remap` transform to add a different unique
				tag from the environment.
				"""
		}
	}
}
