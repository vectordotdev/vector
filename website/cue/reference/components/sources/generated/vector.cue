package metadata

generated: components: sources: vector: configuration: {
	address: {
		description: """
			The socket address to listen for connections on.

			It _must_ include a port.
			"""
		required: true
		type: string: {}
	}
	keepalive: {
		description: "Configuration of gRPC server keepalive parameters."
		required:    false
		type:        _schemaDefinitions["vector::sources::util::grpc::GrpcKeepaliveConfig"]
	}
	tls: {
		description: "Configures the TLS options for incoming/outgoing connections."
		required:    false
		type:        _schemaDefinitions["core::option::Option<vector_core::tls::settings::TlsEnableableConfig>"]
	}
	version: {
		description: "Version of the configuration."
		required:    false
		type: string: enum: "2": "Marker value for version two."
	}
}
