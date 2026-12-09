package metadata

generated: components: sources: datadog_agent: configuration: {
	acknowledgements: {
		deprecated: true
		description: """
			Controls how acknowledgements are handled by this source.

			This setting is **deprecated** in favor of enabling `acknowledgements` at the [global][global_acks] or sink level.

			Enabling or disabling acknowledgements at the source level has **no effect** on acknowledgement behavior.

			See [End-to-end Acknowledgements][e2e_acks] for more information on how event acknowledgement is handled.

			[global_acks]: https://vector.dev/docs/reference/configuration/global-options/#acknowledgements
			[e2e_acks]: https://vector.dev/docs/architecture/end-to-end-acknowledgements/
			"""
		required: false
		type:     _schemaDefinitions["bool_or_struct::vector_core::config::SourceAcknowledgementsConfig"]
	}
	address: {
		description: """
			The socket address to accept connections on.

			It _must_ include a port.
			"""
		required: true
		type: string: examples: ["0.0.0.0:80", "localhost:80"]
	}
	decoding: {
		description: """
			Configures how events are decoded from raw bytes. Note some decoders can also determine the event output
			type (log, metric, trace).
			"""
		required: false
		type:     _schemaDefinitions["derived::codecs::decoding::DeserializerConfig::185fc3d66caef78f8b28ff32"]
	}
	disable_llmobs: {
		deprecated:         true
		deprecated_message: "This option has been deprecated, use `enabled_data_types` instead."
		description:        "If this is set to `true`, LLM Observability events are not accepted by the component."
		required:           false
		type: bool: {}
	}
	disable_logs: {
		deprecated:         true
		deprecated_message: "This option has been deprecated, use `enabled_data_types` instead."
		description:        "If this is set to `true`, logs are not accepted by the component."
		required:           false
		type: bool: {}
	}
	disable_metrics: {
		deprecated:         true
		deprecated_message: "This option has been deprecated, use `enabled_data_types` instead."
		description:        "If this is set to `true`, metrics are not accepted by the component."
		required:           false
		type: bool: {}
	}
	disable_traces: {
		deprecated:         true
		deprecated_message: "This option has been deprecated, use `enabled_data_types` instead."
		description:        "If this is set to `true`, traces (alpha) are not accepted by the component."
		required:           false
		type: bool: {}
	}
	enabled_data_types: {
		description: """
			The data types accepted by the component. Defaults to all data types except `apm_stats`.

			When `multiple_outputs` is enabled, each data type is sent to its own output.
			Data types disabled by the deprecated `disable_*` options are removed from this list.
			"""
		required: false
		type: array: items: type: string: {
			enum: {
				apm_stats: """
					APM stats (alpha), emitted as received (still encoded and compressed).

					Not enabled by default. Requires `multiple_outputs`.
					"""
				llmobs:  "LLM Observability events."
				logs:    "Logs."
				metrics: "Metrics."
				traces:  "Traces (alpha)."
			}
			examples: ["logs", "metrics", "traces"]
		}
	}
	framing: {
		description: """
			Framing configuration.

			Framing handles how events are separated when encoded in a raw byte form, where each event is
			a frame that must be prefixed, or delimited, in a way that marks where an event begins and
			ends within the byte stream.
			"""
		required: false
		type:     _schemaDefinitions["derived::codecs::decoding::FramingConfig::2a4f9b813a8f495175f80ccf"]
	}
	keepalive: {
		description: "Configuration of HTTP server keepalive parameters."
		required:    false
		type:        _schemaDefinitions["vector::http::KeepaliveConfig"]
	}
	max_trace_expansion_bytes: {
		description: """
			The maximum number of bytes that indexed trace payloads in a single request can expand to
			while being converted into trace events.

			Indexed trace payloads are compact, so the converted events can be much larger than the
			request body. A string is stored once and referenced from any number of spans, and each
			reference becomes its own copy. Numbers, booleans, and ids that become tag strings or list
			elements also take more bytes than they did on the wire: the double `5e-324` is an 8-byte
			value in a payload but a 326-byte tag. This limit counts the bytes of the converted events
			and of the intermediate values built while converting them.
			Requests that would exceed it are rejected with an HTTP 422 Unprocessable Entity response.
			"""
		required: false
		type: uint: {
			default: 104857600
			unit:    "bytes"
		}
	}
	multiple_outputs: {
		description: """
			If this is set to `true`, logs, metrics, and traces (alpha) are sent to different outputs.

			For a source component named `agent`, the received logs, metrics, and traces (alpha) can then be
			configured as input to other components by specifying `agent.logs`, `agent.metrics`, and
			`agent.traces`, respectively. When `apm_stats` is listed in `enabled_data_types`, APM stats are
			sent to `agent.apm_stats`.
			"""
		required: false
		type: bool: default: false
	}
	parse_ddtags: {
		description: """
			If this is set to `true`, when log events contain the field `ddtags`, the string value that
			contains a list of key:value pairs set by the Agent is parsed and expanded into an array.
			"""
		required: false
		type: bool: default: false
	}
	send_timeout_secs: {
		description: """
			The timeout before responding to requests with a HTTP 503 Service Unavailable error.

			If not set, responses to completed requests will block indefinitely until connected
			transforms or sinks are ready to receive the events. When this happens, the sending Datadog
			Agent will eventually time out the request and drop the connection, resulting Vector
			generating an "Events dropped." error and incrementing the `component_discarded_events_total`
			internal metric. By setting this option to a value less than the Agent's timeout, Vector
			will instead respond to the Agent with a HTTP 503 Service Unavailable error, emit a warning,
			and increment the `component_timed_out_events_total` internal metric instead.
			"""
		required: false
		type: float: {}
	}
	split_metric_namespace: {
		description: """
			If this is set to `true`, metric names are split at the first '.' into a namespace and name.
			For example, `system.cpu.usage` would be split into namespace `system` and name `cpu.usage`.
			If `false`, the full metric name is used without splitting. This may be useful if you are using a
			default namespace for metrics in sinks connected to this source.
			"""
		required: false
		type: bool: default: true
	}
	store_api_key: {
		description: """
			If this is set to `true`, when incoming events contain a Datadog API key, it is
			stored in the event metadata and used if the event is sent to a Datadog sink.
			"""
		required: false
		type: bool: default: true
	}
	tls: {
		description: "Configures the TLS options for incoming/outgoing connections."
		required:    false
		type:        _schemaDefinitions["core::option::Option<vector_core::tls::settings::TlsEnableableConfig>"]
	}
	traces_layout: {
		description: """
			The event layout used for traces received by this source.

			`legacy` emits the legacy Datadog trace event shape for both legacy and indexed (`idx`)
			trace payloads. `native` emits the idx-native event shape for both legacy and indexed
			trace payloads, keeping idx types such as bools and arrays, preserving separate chunk,
			payload, and agent tag levels, and marking events so the `datadog_traces` sink sends
			them as indexed payloads (`idxTracerPayloads`). For indexed payloads, an unset tag
			becomes an empty string, and an unset span attribute is omitted.
			"""
		required: false
		type: string: {
			default: "legacy"
			enum: {
				legacy: """
					The legacy Datadog trace event shape.

					Both legacy and indexed traces are converted into the legacy Datadog trace event shape.
					"""
				native: """
					The idx-native event shape.

					Both legacy and indexed traces are emitted in the idx-native event shape. Bools, numbers,
					arrays, and key-value lists keep their types, and separate chunk, payload, and agent tag
					levels are preserved. For indexed payloads, an unset tag becomes an empty string, and an
					unset span attribute is omitted. The `datadog_traces` sink sends these events as indexed
					payloads.
					"""
			}
		}
	}
}
