package metadata

components: sources: snmp: {
	title: "SNMP"

	classes: {
		delivery:         "at_least_once"
		deployment_roles: ["aggregator", "daemon"]
		development:      "beta"
		egress_method:    "batch"
		stateful:         false
	}

	features: {
		acknowledgements: false
		collect: {
			checkpoint: enabled: false
			from: {
				service: services.snmp

				interface: {
					socket: {
						api: {
							title: "SNMP"
							url:   urls.snmp
						}
						direction: "outgoing"
						protocols: ["udp"]
						ssl:       "disabled"
					}
				}
			}
			proxy: enabled: false
		}
		multiline: enabled: false
	}

	support: {
		requirements: [
			"OIDs must be numeric. MIB names, such as `sysUpTime`, are not supported.",
		]

		warnings: []
	}

	installation: {
		platform_name: null
	}

	configuration: generated.components.sources.snmp.configuration & {
		// At least one is required, and both can be set. This makes the generated examples include
		// `fields`. It is not set in the Rust code, where it would make the two mutually exclusive.
		fields: {
			required_one_of:       ["fields", "tables"]
			required_one_of_group: "fields, tables, or both"
		}
		tables: {
			required_one_of:       ["fields", "tables"]
			required_one_of_group: "fields, tables, or both"
		}
	}

	examples: [
		{
			title: "Collect uptime and interface traffic"
			configuration: {
				endpoints: ["udp://192.168.1.1:161"]
				community: "public"
				fields: [
					{
						name:   "sys_name"
						oid:    "1.3.6.1.2.1.1.5.0"
						is_tag: true
					},
					{
						name:  "uptime_seconds"
						oid:   "1.3.6.1.2.1.1.3.0"
						scale: 0.01
					},
				]
				tables: [
					{
						name:         "interface"
						inherit_tags: ["sys_name"]
						columns: [
							{
								name:   "name"
								oid:    "1.3.6.1.2.1.31.1.1.1.1"
								is_tag: true
							},
							{
								name: "in_octets"
								oid:  "1.3.6.1.2.1.31.1.1.1.6"
							},
						]
					},
				]
			}
			input: ""
			output: [
				{
					metric: {
						kind:      "absolute"
						name:      "uptime_seconds"
						namespace: "snmp"
						tags: {
							endpoint: "udp://192.168.1.1:161"
							sys_name: "router1"
						}
						gauge: value: 86400.0
					}
				},
				{
					metric: {
						kind:      "absolute"
						name:      "interface_in_octets"
						namespace: "snmp"
						tags: {
							endpoint: "udp://192.168.1.1:161"
							index:    "1"
							name:     "eth0"
							sys_name: "router1"
						}
						counter: value: 5000.0
					}
				},
				{
					metric: {
						kind:      "absolute"
						name:      "up"
						namespace: "snmp"
						tags: endpoint: "udp://192.168.1.1:161"
						gauge: value:   1.0
					}
				},
			]
		},
	]

	how_it_works: {
		unreachable_devices: {
			title: "Unreachable devices"
			body: """
				After each poll, the `up` metric shows whether the device responded: `1` if it did, or
				`0` if it did not. A slow or unreachable device does not delay the others.
				"""
		}
		text_values: {
			title: "Text values"
			body: """
				Metric values must be numbers. To use a text value, such as an interface name, set
				`is_tag` to add it as a tag. If a device reports a number as text, set `conversion` to
				`int` or `float`.
				"""
		}
		missing_metrics: {
			title: "Missing metrics"
			body: """
				If a tag or a table column cannot be read or converted, the metrics that depend on it
				are skipped until the next poll. This avoids sending metrics with missing tags.
				"""
		}
	}

	output: metrics: {
		up: {
			description:       "Whether the device responded during the last poll: `1` if it did, `0` if it did not."
			type:              "gauge"
			default_namespace: "snmp"
			tags: {
				endpoint: {
					description: "The device the metric came from. Set `endpoint_tag` to rename this tag."
					required:    false
					examples:    ["udp://192.168.1.1:161"]
				}
			}
		}
	}

	telemetry: metrics: {
		collect_completed_total:  components.sources.internal_metrics.output.metrics.collect_completed_total
		collect_duration_seconds: components.sources.internal_metrics.output.metrics.collect_duration_seconds
	}
}
