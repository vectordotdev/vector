package metadata

_schemaDefinitions: "vector_core::event::metric::value::NativeHistogramBuckets": object: options: {
	float_counts: {
		description: "Absolute floating-point bucket counts."
		required:    true
		type: array: items: type: float: {}
	}
	integer_deltas: {
		description: """
			Delta-encoded integer bucket counts.

			The first value is the absolute count of the first bucket. Each subsequent value is the difference from the
			previous bucket's count.
			"""
		required: true
		type: array: items: type: int: {}
	}
}
