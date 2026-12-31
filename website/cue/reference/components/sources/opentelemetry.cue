package metadata

components: sources: opentelemetry: {
	_grpc_port: 4317
	_http_port: 4318

	title: "OpenTelemetry"

	classes: {
		delivery:         "at_least_once"
		deployment_roles: ["daemon", "aggregator"]
		development:      "beta"
		egress_method:    "stream"
		stateful:         false
	}

	features: {
		auto_generated:   true
		acknowledgements: true
		multiline: enabled: false
		receive: {
			from: {
				service: services.opentelemetry

				interface: socket: {
					direction: "incoming"
					port:      _grpc_port
					protocols: ["tcp"]
					ssl:       "optional"
				}
			}
			tls: {
				// enabled per listener below
				enabled: false
			}
		}
	}

	support: {
		requirements: []
		warnings:     []
	}

	installation: {
		platform_name: null
	}

	configuration: generated.components.sources.opentelemetry.configuration

	outputs: [
		{
			name: "logs"
			description: """
				Received log events will go to this output stream. Use `<component_id>.logs` as an input to downstream transforms and sinks.
				"""
		},
		{
			name: "traces"
			description: """
				Received trace events will go to this output stream. Use `<component_id>.traces` as an input to downstream transforms and sinks.
				"""
		},
		{
			name: "metrics"
			description: """
				Received metric events will go to this output stream. Use `<component_id>.metrics` as an input to downstream transforms and sinks.
				"""
		},
	]

	output: {
		logs: event: {
			description: "An individual log event from a batch of events received through an OTLP request. The following schema applies when logs use native conversion, which is the default. When `decoding.codec` is `otlp`, this schema applies only if `decoding.signal_types` excludes `logs`."
			fields: {
				attributes: {
					description: "Attributes that describe the specific event occurrence."
					required:    false
					type: object: {
						examples: [
							{
								"http.status.code":          500
								"http.url":                  "http://example.com"
								"my.custom.application.tag": "hello"
							},
							{
								"http.scheme":      "https"
								"http.host":        "donut.mycie.com"
								"http.target":      "/order"
								"http.method":      "post"
								"http.status_code": 500
								"http.flavor":      "1.1"
								"http.user_agent":  "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_14_0) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/80.0.3987.149 Safari/537.36"
							},
						]
					}
				}
				resources: {
					description: "Set of attributes that describe the resource."
					required:    false
					type: object: {
						examples: [
							{
								"service.name":    "donut_shop"
								"service.version": "2.0.0"
								"k8s.pod.uid":     "1138528c-c36e-11e9-a1a7-42010a800198"
							},
							{
								"container.name": "vector"
							},
						]
					}
				}
				"scope.name": {
					description: "Instrumentation scope name (often logger name)."
					required:    false
					type: string: {
						default:  null
						examples: ["some.module.name"]
					}
				}
				"scope.version": {
					description: "Instrumentation scope version."
					required:    false
					type: string: {
						default:  null
						examples: ["1.2.3"]
					}
				}
				"scope.attributes": {
					description: "Set of attributes that belong to the instrumentation scope."
					required:    false
					type: object: {
						examples: [
							{
								"attr1": "value1"
								"attr2": "value2"
								"attr3": "value3"
							},
						]
					}
				}
				"scope.dropped_attributes_count": {
					description: "Number of attributes dropped from the instrumentation scope (if not zero)."
					required:    false
					type: uint: {
						unit: null
					}
				}
				message: {
					description: "Contains the body of the log record."
					required:    false
					type: string: {
						default:  null
						examples: ["20200415T072306-0700 INFO I like donuts"]
					}
				}
				trace_id: {
					description: "Request trace id as defined in W3C Trace Context. Can be set for logs that are part of request processing and have an assigned trace id."
					required:    false
					type: string: {
						default:  null
						examples: ["66346462623365646437363566363230"]
					}
				}
				span_id: {
					description: "Can be set for logs that are part of a particular processing span."
					required:    false
					type: string: {
						default:  null
						examples: ["43222c2d51a7abe3"]
					}
				}
				severity_number: {
					description: """
						Numerical value of the severity.

						Smaller numerical values correspond to less severe events (such as debug events), larger numerical values correspond to more severe events (such as errors and critical events).
						"""
					required: false
					type: uint: {
						default:  null
						unit:     null
						examples: [3, 9, 17, 24]
					}
				}
				severity_text: {
					description: "Severity text (also known as log level)."
					required:    false
					type: string: {
						default:  null
						examples: ["TRACE3", "INFO", "ERROR", "FATAL4"]
					}
				}
				flags: {
					description: "Trace flag as defined in W3C Trace Context specification."
					required:    false
					type: uint: {
						default: null
						unit:    null
					}
				}
				timestamp: {
					description: """
						The UTC Datetime when the event occurred. If this value is unset, or `0`, it will be set to the `observed_timestamp` field.

						This field is converted from the `time_unix_nano` Protobuf field.
						"""
					required: true
					type: timestamp: {}
				}
				observed_timestamp: {
					description: """
						The UTC Datetime when the event was observed by the collection system. If this value is unset, or `0`, it will be set to the current time.

						This field is converted from the `observed_time_unix_nano` Protobuf field.
						"""
					required: true
					type: timestamp: {}
				}
				dropped_attributes_count: {
					description: "Counts for attributes dropped due to collection limits."
					required:    true
					type: uint: {
						unit: null
					}
				}
			}
		}
		metrics: "": {
			description: "Metric events that may be emitted by this source."
		}
		traces: "": {
			description: "Trace events that may be emitted by this source."
		}
	}

	how_it_works: {
		cors: {
			title: "Cross-origin HTTP requests"
			body: """
				To receive OTLP/HTTP data directly from a browser on another origin, configure `http.cors`:

				```yaml
				sources:
				  otlp:
				    type: opentelemetry
				    grpc:
				      address: 0.0.0.0:4317
				    http:
				      address: 0.0.0.0:4318
				      cors:
				        allowed_origins: ["https://app.example.com"]
				        allowed_headers: ["Authorization"]
				        max_age_secs: 3600
				```

				CORS is disabled when this block is omitted and does not affect the gRPC listener.
				Origins are matched exactly, including the scheme and port, without a trailing slash.
				Use `["*"]` to permit any origin; subdomain wildcards are not supported.
				An empty list rejects every cross-origin request. `Content-Type` and `Content-Encoding`
				are always allowed. Only `POST` is permitted as a cross-origin ingestion method.

				Preflight `OPTIONS` requests do not generate events or consume ingestion concurrency
				permits. Disallowed origins receive HTTP 403. Allowed origins receive CORS headers
				on successful responses and errors, including request-limit errors.
				Requests without an `Origin` header retain normal ingestion behavior.

				CORS does not authenticate senders. Credentialed browser requests (such as requests
				with cookies) are not supported.
				"""
		}
		otlp_decoding: {
			title: "OTLP Decoding Usage"
			body: """
				Set `decoding.codec` to `otlp` to preserve the OTLP representation of incoming events.
				Use `decoding.signal_types` to select which signals retain that representation; unlisted signals
				are still accepted and converted to Vector's native format. Omitting `signal_types` preserves
				OTLP for all signals, while an empty list uses native conversion for all signals. Omitting
				`decoding` also uses native conversion for all signals.

				The following example preserves OTLP logs and forwards them to an OpenTelemetry collector
				without a `remap` transform. Metrics and traces continue to use native conversion.

				```yaml
				sources:
				  otel:
				    type: opentelemetry
				    grpc:
				      address: 0.0.0.0:4317
				    http:
				      address: 0.0.0.0:4318
				    decoding:
				      codec: otlp
				      signal_types: ["logs"]
				sinks:
				  otel_sink:
				    inputs:
				      - otel.logs
				    type: opentelemetry
				    protocol: http
				    uri: http://localhost:5318/v1/logs
				    encoding:
				      codec: otlp
				```

				To preserve OTLP metrics or traces, include `metrics` or `traces` in `signal_types` and route
				the corresponding source output to an OTLP sink. Metrics preserved as OTLP are emitted as
				Vector log events, so native metric transforms such as `aggregate` cannot process them.
				To use native metric transforms, exclude `metrics` from `signal_types`.

				The legacy `use_otlp_decoding` option is deprecated. See the
				[migration guide](/deprecations/#opentelemetry-use_otlp_decoding) for existing configurations.
				"""
		}
		tls: {
			title: "Transport Layer Security (TLS)"
			body: """
				Vector uses [OpenSSL](\(urls.openssl)) for TLS protocols due to OpenSSL's maturity. You can
				enable and adjust TLS behavior via the `grpc.tls.*` and `http.tls.*` options and/or via an
				[OpenSSL configuration file](\(urls.openssl_conf)). The file location defaults to
				`/usr/local/ssl/openssl.cnf` or can be specified with the `OPENSSL_CONF` environment variable.
				"""
		}
		traces: {
			title: "Ingest OTLP traces"
			body: """
				Trace support is experimental and subject to change as Vector has no strongly-typed structure for traces internally. Instead traces are stored as a key/value map similar to logs. This may change in the future to be a structured format.
				"""
		}
		metrics: {
			title: "Ingest metrics"
			body: """
				Metrics support is experimental and subject to change due to structural differences between the internal Vector metric data model and OpenTelemetry.
				If aggregation temporality is supported for an OpenTelemetry metric type, it influences the corresponding Vector metric kind as follows: If temporality is set to Delta, the metric kind is Incremental; otherwise, it is Absolute.
				Metric type mappings:
				Gauge is mapped to a Vector Gauge;
				Sum is mapped to a Vector Counter if `is_monotonic` is true, to Vector Gauge if `is_monotonic` is false;
				Histogram is mapped to a Vector AggregatedHistogram;
				Exponential Histogram is also mapped to a Vector AggregatedHistogram, bucket boundaries are reconstructed from the exponential scale;
				Summary is mapped to a Vector Aggregated Summary.
				"""
		}
		metric_staleness: {
			title: "OTLP staleness markers"
			body: """
				An OTLP data point flagged `NO_RECORDED_VALUE` (the equivalent of a Prometheus
				"staleness marker") decodes to a `NaN` metric value using the exact bit pattern
				that the Prometheus remote-write spec requires: `0x7ff0000000000002`. This lets
				the decoded metric reach a downstream `prometheus_remote_write` sink as a valid
				staleness marker instead of a fabricated zero.

				This substitution only applies to a **cumulative** data point (OTLP aggregation
				temporality `Cumulative`, Vector `MetricKind::Absolute`). A flagged **delta**
				point (`Delta` temporality, `MetricKind::Incremental`) decodes to a zero value (or,
				for a histogram sum, to no sum at all) instead of `NaN`. Sinks that reconstruct a
				cumulative total from deltas, such as `prometheus_remote_write`'s own
				normalization, add every delta onto a cached running total; adding `NaN` there
				would poison that total so every later valid sample for the series also comes out
				as `NaN`. `Summary` data points have no delta form in OTLP, so this does not apply
				to them.

				For a `Sum` or `Gauge` data point, the flagged value itself goes stale. For a
				`Histogram` or `ExponentialHistogram` data point, the `sum` field goes stale (and
				is populated even when the point carried no sum at all) for a cumulative point
				only. For a `Summary` data point, the `sum` and every quantile value go stale,
				since OTLP has no way to mark a single quantile as stale on its own.
				"""
		}
	}

	telemetry: metrics: {
		component_request_active:             components.sources.internal_metrics.output.metrics.component_request_active
		component_request_concurrency_limit:  components.sources.internal_metrics.output.metrics.component_request_concurrency_limit
		component_timed_out_requests_total:   components.sources.internal_metrics.output.metrics.component_timed_out_requests_total
		component_load_shed_requests_total:   components.sources.internal_metrics.output.metrics.component_load_shed_requests_total
		grpc_server_handler_duration_seconds: components.sources.internal_metrics.output.metrics.grpc_server_handler_duration_seconds
		grpc_server_messages_received_total:  components.sources.internal_metrics.output.metrics.grpc_server_messages_received_total
		grpc_server_messages_sent_total:      components.sources.internal_metrics.output.metrics.grpc_server_messages_sent_total
		http_server_handler_duration_seconds: components.sources.internal_metrics.output.metrics.http_server_handler_duration_seconds
		http_server_requests_received_total:  components.sources.internal_metrics.output.metrics.http_server_requests_received_total
		http_server_responses_sent_total:     components.sources.internal_metrics.output.metrics.http_server_responses_sent_total
	}
}
