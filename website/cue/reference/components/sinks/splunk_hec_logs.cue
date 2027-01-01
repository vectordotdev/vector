package metadata

components: sinks: splunk_hec_logs: {
	title: "Splunk HEC logs"

	classes: {
		delivery:          "at_least_once"
		development:       "stable"
		egress_method:     "batch"
		service_providers: ["Splunk"]
		stateful:          false
	}

	features: {
		auto_generated:   true
		acknowledgements: true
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
				algorithms: ["gzip"]
				levels:     ["none", "fast", "default", "best", 0, 1, 2, 3, 4, 5, 6, 7, 8, 9]
			}
			encoding: {
				enabled: true
				codec: {
					enabled: true
					enum:    ["json", "text"]
				}
			}
			proxy: enabled: true
			request: {
				enabled: true
				headers: false
			}
			tls: {
				enabled:                true
				can_verify_certificate: true
				can_verify_hostname:    true
				enabled_default:        false
				enabled_by_scheme:      true
			}
			to: {
				service: services.splunk

				interface: {
					socket: {
						api: {
							title: "Splunk HEC event endpoint"
							url:   urls.splunk_hec_event_endpoint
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
		requirements: []
		warnings:     []
	}

	configuration: generated.components.sinks.splunk_hec_logs.configuration & {
		default_token: type: string: examples: ["SECRET[splunk_secrets.token]"]
		indexed_fields: type: object: examples: [{
			location: "MYLOCATION"
			region:   "{{ site.region }}"
		}]
	}

	input: {
		logs:    true
		metrics: null
		traces:  false
	}

	telemetry: metrics: {
		http_client_responses_total:      components.sources.internal_metrics.output.metrics.http_client_responses_total
		http_client_response_rtt_seconds: components.sources.internal_metrics.output.metrics.http_client_response_rtt_seconds
	}

	how_it_works: sinks._splunk_hec.how_it_works
}
