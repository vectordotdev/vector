package metadata

_schemaDefinitions: "vector::sources::snmp::config::FieldConfig": object: options: {
	conversion: {
		description: """
			How to convert the value.

			By default, text is used as is, and binary data is hex-encoded.
			"""
		required: false
		type: string: enum: {
			float:  "Converts text to a decimal number."
			hwaddr: "Formats binary data as a MAC address, such as `00:1a:2b:3c:4d:5e`. Only allowed for tags."
			int:    "Converts text to a whole number, dropping any fraction."
			ipaddr: "Formats binary data as an IPv4 or IPv6 address. Only allowed for tags."
		}
	}
	is_tag: {
		description: "Whether to use the value as a tag instead of a metric."
		required:    false
		type: bool: default: false
	}
	metric_type: {
		description: """
			The type of metric to emit.

			By default, SNMP counters become counters, and all other numbers become gauges. Not allowed for
			tags.
			"""
		required: false
		type: string: enum: {
			counter: "A counter, for values that only increase."
			gauge:   "A gauge."
		}
	}
	name: {
		description: """
			The name of the metric or tag.

			Metrics from a table column also start with the table name, such as `interface_in_octets`.
			"""
		required: true
		type: string: examples: [
			"uptime"
		]
	}
	oid: {
		description: """
			The numeric OID of the value.

			For a single value, use the full OID, which usually ends in `.0`. For a table column, use the
			OID of the column.
			"""
		required: true
		type: string: examples: ["1.3.6.1.2.1.1.3.0"]
	}
	scale: {
		description: """
			A number to multiply the value by.

			For example, use `0.01` to convert hundredths of a second to seconds. Not allowed for tags.
			"""
		required: false
		type: float: examples: [
			0.01
		]
	}
}
