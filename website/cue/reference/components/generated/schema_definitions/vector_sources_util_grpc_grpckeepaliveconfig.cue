package metadata

_schemaDefinitions: "vector::sources::util::grpc::GrpcKeepaliveConfig": object: options: {
	max_connection_age_grace_secs: {
		description: """
			How long in-flight requests may continue after the GOAWAY before the server closes the
			connection.

			When unset, the server waits for them to finish. This setting only applies when
			`max_connection_age_secs` is set.
			"""
		required: false
		type: uint: {
			examples: [
				30
			]
			unit: "seconds"
		}
	}
	max_connection_age_secs: {
		description: """
			The maximum amount of time a connection may exist before the server closes it gracefully.

			The server sends an HTTP/2 GOAWAY frame, lets in-flight requests finish, and then closes
			the connection. Clients open a new connection for later requests.

			When unset, connections are not closed based on age.
			"""
		required: false
		type: uint: {
			examples: [
				300
			]
			unit: "seconds"
		}
	}
}
