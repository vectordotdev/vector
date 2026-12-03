package metadata

components: sinks: blackhole: {
	title: "Blackhole"

	classes: {
		delivery:          "at_least_once"
		development:       "stable"
		egress_method:     "stream"
		service_providers: []
		stateful:          false
	}

	features: {
		auto_generated:   true
		acknowledgements: true
		healthcheck: enabled: false
		send: {
			compression: enabled: false
			encoding: enabled:    false
			request: enabled:     false
			tls: enabled:         false
		}
	}

	support: {
		requirements: []
		warnings:     []
	}

	configuration: generated.components.sinks.blackhole.configuration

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
		traces: true
	}
}
