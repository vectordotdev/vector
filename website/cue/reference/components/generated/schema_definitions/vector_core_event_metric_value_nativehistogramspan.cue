package metadata

_schemaDefinitions: "vector_core::event::metric::value::NativeHistogramSpan": object: options: {
	length: {
		description: "Number of consecutive buckets in this span."
		required:    true
		type: uint: {}
	}
	offset: {
		description: "Gap in bucket indices from the end of the previous span. For the first span, the offset is from index zero."
		required:    true
		type: int: {}
	}
}
