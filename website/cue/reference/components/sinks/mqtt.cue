package metadata

components: sinks: mqtt: {
	title: "MQTT"

	classes: {
		delivery:          "best_effort"
		development:       "beta"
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
			encoding: {
				enabled: true
				codec: {
					enabled: true
					enum:    ["json", "text"]
				}
			}
			proxy: enabled:   true
			request: enabled: false
			tls: {
				enabled:                true
				can_verify_certificate: true
				can_verify_hostname:    true
				enabled_default:        false
				enabled_by_scheme:      false
			}
			to: {
				service: services.mqtt
				interface: {
					socket: {
						direction: "outgoing"
						protocols: ["tcp"]
						ssl:       "optional"
					}
				}
			}
		}
	}

	support: {
		targets: {
			"aarch64-unknown-linux-gnu":      true
			"aarch64-unknown-linux-musl":     true
			"armv7-unknown-linux-gnueabihf":  true
			"armv7-unknown-linux-musleabihf": true
			"x86_64-pc-windows-msv":          true
			"x86_64-unknown-linux-gnu":       true
			"x86_64-unknown-linux-musl":      true
		}
		requirements: []
		warnings:     []
	}

	configuration: generated.components.sinks.mqtt.configuration & {
		topic: type: string: examples: ["my-topic"]
	}

	input: {
		logs:    true
		metrics: null
		traces:  false
	}

	telemetry: metrics: {
		open_connections:                     components.sources.internal_metrics.output.metrics.open_connections
		connection_shutdown_total:            components.sources.internal_metrics.output.metrics.connection_shutdown_total
		component_errors_total:               components.sources.internal_metrics.output.metrics.component_errors_total
		component_discarded_events_total:     components.sources.internal_metrics.output.metrics.component_discarded_events_total
		component_received_events_total:      components.sources.internal_metrics.output.metrics.component_received_events_total
		component_received_events_count:      components.sources.internal_metrics.output.metrics.component_received_events_count
		component_received_event_bytes_total: components.sources.internal_metrics.output.metrics.component_received_event_bytes_total
		component_sent_bytes_total:           components.sources.internal_metrics.output.metrics.component_sent_bytes_total
		component_sent_events_total:          components.sources.internal_metrics.output.metrics.component_sent_events_total
		component_sent_event_bytes_total:     components.sources.internal_metrics.output.metrics.component_sent_event_bytes_total
	}

	how_it_works: {
		proxy: {
			title: "Connecting through a proxy"
			body: """
				By default, the `mqtt` sink connects to the broker directly. Set `use_proxy` to `true` to
				connect through an HTTP proxy instead. The sink then applies its `proxy` settings, the global
				`proxy` settings, and the `HTTP_PROXY`, `HTTPS_PROXY`, and `NO_PROXY` environment variables,
				in the same way as the `http` sink. Without `use_proxy`, these settings are ignored.

				The sink opens an HTTP `CONNECT` tunnel to the broker through the proxy, so TLS to the broker
				stays end to end and the broker's certificate is verified as usual.

				- The `https` proxy is used when `tls` is enabled, and the `http` proxy otherwise.
				- Brokers matching `no_proxy`, including the `host:port` form, are reached directly.
				- Proxy credentials go in the proxy URL, for example
				  `http://user:password@proxy.example.com:3128`. They are sent only when the URL contains a
				  password.
				- For an `https://` proxy, the proxy's certificate is verified only against `proxy_ca_file`
				  when it is set, and against the system root certificates otherwise. IPv6 address literals
				  are not supported for `https://` proxies.

				The `tls` settings, including `tls.ca_file` and the client certificate, only apply to the
				broker and are never used for the proxy. This lets the proxy and the broker use certificates
				from different certificate authorities, for example a corporate proxy and a public cloud
				broker:

				```yaml
				sinks:
				  mqtt:
				    type: mqtt
				    host: iot.example.com
				    port: 443
				    tls:
				      enabled: true
				      ca_file: /etc/vector/broker_ca.pem
				      crt_file: /etc/vector/device.crt
				      key_file: /etc/vector/device.key
				    use_proxy: true
				    proxy_ca_file: /etc/vector/corporate_proxy_ca.pem
				    proxy:
				      https: https://proxy.corp.example.com:3129
				```

				As without a proxy, the broker's certificate is verified only against `tls.ca_file`, so it
				must be set when `tls` is enabled. On startup, the sink logs whether it connects through a
				proxy, and which one.

				Many proxies only allow `CONNECT` to port 443. If the proxy refuses the tunnel, use a broker
				port the proxy allows, for example 443 with the `tls.alpn_protocols` the broker requires.
				"""
		}
	}
}
