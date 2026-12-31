package metadata

generated: components: sources: snmp_trap: configuration: {
	address: {
		description: """
			The IPv4 or IPv6 socket address to listen for SNMP traps on.

			SNMP traps are typically sent to UDP port 162.
			"""
		required: true
		type: string: examples: ["0.0.0.0:162", "127.0.0.1:1162"]
	}
	communities: {
		description: """
			A list of SNMP community strings to accept.

			Omit this option to accept all communities. An empty list rejects all traps.
			Vector compares the exact bytes and never adds the community field to the event.
			"""
		required: false
		type: array: items: type: string: examples: ["public"]
	}
	host_key: {
		description: """
			Overrides the peer host field in the legacy log namespace.

			In the legacy namespace, use event field paths without array indices for metadata.
			Metadata keys cannot overlap trap fields or one another.
			The value is the peer host's IP address. For example, `192.168.1.1`.

			By default, the [global `log_schema.host_key` option][global_host_key] is used.

			Set to `""` to suppress this key. The Vector namespace always uses `%snmp_trap.host`.

			[global_host_key]: https://vector.dev/docs/reference/configuration/global-options/#log_schema.host_key
			"""
		required: false
		type: string: {}
	}
	receive_buffer_bytes: {
		description: """
			The size of the receive buffer used for the listening socket.

			This should not typically need to be changed.
			"""
		required: false
		type: uint: unit: "bytes"
	}
}
