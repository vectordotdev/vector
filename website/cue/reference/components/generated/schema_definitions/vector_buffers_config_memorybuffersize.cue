package metadata

_schemaDefinitions: "vector_buffers::config::MemoryBufferSize": object: options: {
	max_events: {
		description: "The maximum number of events allowed in the buffer."
		required:    false
		type: uint: default: 500
	}
	max_size: {
		description: "The maximum allowed amount of allocated memory the buffer can hold."
		required:    true
		type: uint: unit: "bytes"
	}
}
