package metadata

_schemaDefinitions: "vector_core::event::metric::value::NativeHistogramCount": object: options: {
	float: {
		description: "Floating-point count value."
		required:    true
		type: float: {}
	}
	integer: {
		description: "Integer count value."
		required:    true
		type: uint: {}
	}
}
