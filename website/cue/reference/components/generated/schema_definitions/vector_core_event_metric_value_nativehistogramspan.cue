package metadata

_schemaDefinitions: "vector_core::event::metric::value::NativeHistogramSpan": object: options: {
	length: {
		description: "Number of consecutive buckets in this span."
		required:    true
		type: uint: {}
	}
	offset: {
		description: "Gap in bucket indices from the previous span (or from zero for the first span)."
		required:    true
		type: int: {}
	}
}
