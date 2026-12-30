package metadata

_schemaDefinitions: "vector::sources::snmp::config::FieldConfig": object: options: {
	conversion: {
		description: """
			Converts the value before it is used.

			Without a conversion, octet strings that are printable UTF-8 text are used as is, and any
			other octet strings are hex-encoded.
			"""
		required: false
		type: string: enum: {
			float: "Parses text as a floating-point number. Values that are already numbers are unchanged."
			hwaddr: """
				Formats an octet string as a colon-separated hardware address, such as
				`00:1a:2b:3c:4d:5e`. An empty octet string produces no tag. Only allowed for tags.
				"""
			int: """
				Parses text as a number and truncates it to an integer. Values that are already integers are
				unchanged.
				"""
			ipaddr: """
				Formats a 4-byte or 16-byte octet string as an IPv4 or IPv6 address.
				An empty octet string produces no tag. Only allowed for tags.
				"""
		}
	}
	is_tag: {
		description: "Whether the value is used as a tag instead of being emitted as a metric."
		required:    false
		type: bool: default: false
	}
	metric_type: {
		description: """
			Overrides the metric type derived from the SNMP type.

			By default, `Counter32` and `Counter64` values become counters and all other numeric values
			become gauges. Not allowed for tags.
			"""
		required: false
		type: string: enum: {
			counter: "A monotonically increasing counter."
			gauge:   "A gauge."
		}
	}
	name: {
		description: """
			The name of the metric or tag.

			For table columns, the metric name is prefixed with the table name.
			"""
		required: true
		type: string: examples: [
			"uptime"
		]
	}
	oid: {
		description: """
			The object identifier in dotted numeric form.

			For scalar fields, this is the full OID of the instance, usually ending in `.0`.
			For table columns, this is the OID of the column, and each row's index is the remainder
			of the OIDs returned by the walk.
			"""
		required: true
		type: string: examples: ["1.3.6.1.2.1.1.3.0"]
	}
	scale: {
		description: """
			A factor that the value is multiplied by after any conversion.

			Use it for agents that report values in scaled units, such as hundredths of a second.
			Not allowed for tags.
			"""
		required: false
		type: float: examples: [
			0.01
		]
	}
}
