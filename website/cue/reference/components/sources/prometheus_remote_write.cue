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
				from -4 through 8 and integer or floating-point bucket counts. Requests
				containing unsupported schemas are rejected.

				To forward native histograms, connect this source to a `prometheus_remote_write`
				sink with `batch.aggregate: false` to preserve every timestamp.
				"""
		}
		metric_types: {
			title: "Metric type interpretation"
			body: """
				Remote Write v1 carries optional metric-family metadata. When available,
				Vector uses it to reconstruct classic histograms and other metric types.
				Native histogram payloads identify their representation independently
				of metadata and are emitted as absolute native histogram metrics.

				Without metadata, float samples named with a suffix of `_total` are
				emitted as counters. Other float samples are emitted as gauges.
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
