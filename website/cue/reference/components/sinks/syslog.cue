package metadata

components: sinks: syslog: {
	title: "Syslog"

	classes: {
		delivery:          "best_effort"
		development:       "beta"
		egress_method:     "stream"
		service_providers: []
		stateful:          false
	}

	features: {
		acknowledgements: true
		auto_generated:   true
		healthcheck: enabled: true
		send: {
			compression: enabled: false
			encoding: enabled:    false
			send_buffer_bytes: {
				enabled:       true
				relevant_when: "mode = `tcp` or mode = `udp`"
			}
			keepalive: enabled: true
			request: enabled:   false
			tls: {
				enabled:                true
				can_verify_certificate: true
				can_verify_hostname:    true
				enabled_default:        false
				enabled_by_scheme:      false
			}
			to: {
				service: services.syslog

				interface: {
					socket: {
						api: {
							title: "Syslog"
							url:   urls.syslog
						}
						direction: "outgoing"
						protocols: ["tcp", "udp", "unix"]
						ssl:       "optional"
					}
				}
			}
		}
	}

	support: {
		requirements: []
		warnings: [
			"""
				For RFC 5425 syslog over TLS compliance, configure `mode = "tcp"`,
				`tls.enabled = true`, `rfc = "rfc5424"`, and
				`framing.method = "octet_counting"`. The default
				`newline_delimited` framing is not RFC 5425 compliant.
				""",
			"""
				`newline_delimited` stream framing can split messages that contain
				embedded newlines, such as stack traces or multiline JSON. Use
				`framing.method = "octet_counting"` for multiline syslog messages.
				""",
			"""
				Unix datagram sockets, including typical Linux `/dev/log` sockets,
				are not supported by this sink. Use the `socket` sink with
				`mode = "unix_datagram"` for local syslog daemons that require
				datagram sockets.
				""",
			"""
				RFC 3164 timestamps are emitted in UTC.
				""",
			"""
				RFC 5424 uses the `.structured_data` event field. When that field
				is absent on a log from the `syslog` source in the Vector namespace,
				the sink forwards `%syslog.structured_data`.

				To omit structured data from a raw namespaced syslog event, use
				`del(%syslog.structured_data)` in a `remap` transform. The message
				is a string at the event root, so assigning `.structured_data`
				would replace the message. RFC 3164 always omits structured data.
				""",
			"""
				This sink does not expose `except_fields`, `only_fields`, or
				`timestamp_format` transformation options. Use the `socket` sink
				with `encoding.codec = "syslog"` if you need field filtering or
				timestamp formatting before serialization.
				""",
		]
	}

	configuration: generated.components.sinks.syslog.configuration

	input: {
		logs:    true
		metrics: null
		traces:  false
	}

	configuration_examples: [
		{
			title: "UDP RFC 5424"
			configuration: {
				type:    "syslog"
				mode:    "udp"
				address: "syslog.example.com:514"
				rfc:     "rfc5424"
			}
		},
		{
			title: "TCP RFC 5424 with octet-counting and templated severity"
			configuration: {
				type:    "syslog"
				mode:    "tcp"
				address: "syslog.example.com:514"
				framing: method: "octet_counting"
				rfc:      "rfc5424"
				app_name: "vector"
				severity: "{{ .severity }}"
			}
		},
		{
			title: "RFC 5425 over TLS"
			configuration: {
				type:    "syslog"
				mode:    "tcp"
				address: "syslog.example.com:6514"
				framing: method: "octet_counting"
				rfc: "rfc5424"
				tls: enabled: true
			}
		},
	]
}
