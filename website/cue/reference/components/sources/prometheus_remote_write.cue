package metadata

components: sources: prometheus_remote_write: {
	title: "Prometheus Remote Write"

	classes: {
		delivery:         "at_least_once"
		deployment_roles: ["daemon", "sidecar"]
		development:      "beta"
		egress_method:    "batch"
		stateful:         false
	}

	features: {
		auto_generated:   true
		has_auth:         true
		acknowledgements: true
		multiline: enabled: false
		receive: {
			from: {
				service: services.prometheus

				interface: socket: {
					api: {
						title: "Prometheus Remote Write"
						url:   urls.prometheus_remote_write
					}
					direction: "incoming"
					port:      9090
					protocols: ["http"]
					ssl:       "optional"
				}
			}
			tls: {
				enabled:                true
				can_verify_certificate: true
				enabled_default:        false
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

	configuration: generated.components.sources.prometheus_remote_write.configuration

	output: metrics: {
		counter: output._passthrough_counter
		gauge:   output._passthrough_gauge
	}

	how_it_works: {
		native_histograms: {
			title: "Native histogram pass-through"
			body: """
				The source accepts Remote Write v1 native histograms with exponential schemas
				-4 through 8, and with integer or floating-point bucket counts. If a request
				contains an unsupported schema, the source rejects the entire request with
				HTTP 400 Bad Request. No samples or histograms from that request are forwarded.

				To forward native histograms, connect this source to a `prometheus_remote_write`
				sink and set the sink's `batch.aggregate` option to `false` to preserve every timestamp.
				"""
		}
		metric_types: {
			title: "Metric type interpretation"
			body: """
				Remote Write v1 carries optional metric-family metadata. When metadata is present,
				Vector uses it to reconstruct classic histograms, summaries, counters, and gauges.
				Vector emits native histograms as absolute `native_histogram` metrics, whether or
				not metadata is present.

				When metadata isn't present, Vector emits float samples whose names end in `_total`
				as counters, and all other float samples as gauges.
				"""
		}

		duplicate_tag_names: {
			title: "Duplicate tag names"
			body: """
				Multiple tags with the same name are invalid within Prometheus. Prometheus
				itself will reject a metric with duplicate tags. Vector will accept the metric,
				but will only take the last value for each tag name specified.
				"""
		}
	}

	telemetry: metrics: {
		http_server_handler_duration_seconds: components.sources.internal_metrics.output.metrics.http_server_handler_duration_seconds
		http_server_requests_received_total:  components.sources.internal_metrics.output.metrics.http_server_requests_received_total
		http_server_responses_sent_total:     components.sources.internal_metrics.output.metrics.http_server_responses_sent_total
	}
}
