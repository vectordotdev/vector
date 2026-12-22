package metadata

_schemaDefinitions: "derived::466e71b29a04b1b79567cf0b": object: options: {
	codec: {
		description: "The codec to use for batch encoding events."
		required:    true
		type: string: enum: parquet: """
			Encodes events in [Apache Parquet][apache_parquet] columnar format.

			[apache_parquet]: https://parquet.apache.org/
			"""
	}
	compression: {
		description: "Compression codec applied per column page inside the Parquet file."
		required:    false
		type:        _schemaDefinitions["derived::codecs::encoding::format::parquet::ParquetCompression::89ef0dc1b928b632c7057818"]
	}
	schema_file: {
		description: """
			Path to a native Parquet schema file (`.schema`).

			Required unless `schema_mode` is `auto_infer`. The file must contain a valid
			Parquet message type definition.
			"""
		required: false
		type: string: {}
	}
	schema_mode: {
		description: "Controls how events that contain fields not present in the schema are handled."
		required:    false
		type: string: {
			default: "relaxed"
			enum: {
				auto_infer: "Automatically infer schema based on the batch. No schema file is needed."
				relaxed:    "Missing fields become null. Extra fields are silently dropped."
				strict:     "Missing fields become null. Extra fields cause an error."
			}
		}
	}
}
