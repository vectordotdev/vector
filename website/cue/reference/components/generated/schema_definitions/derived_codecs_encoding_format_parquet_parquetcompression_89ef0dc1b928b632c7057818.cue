package metadata

_schemaDefinitions: "derived::codecs::encoding::format::parquet::ParquetCompression::89ef0dc1b928b632c7057818": object: options: {
	algorithm: {
		description: "Compression codec applied per column page inside the Parquet file."
		required:    false
		type: string: {
			default: "snappy"
			enum: {
				gzip:   "Gzip compression. Level must be between 1 and 9."
				lz4:    "LZ4 raw compression"
				none:   "No compression"
				snappy: "Snappy compression (no level)."
				zstd:   "Zstd compression. Level must be between 1 and 21."
			}
		}
	}
	level: {
		description:   "Compression level (1–21). This is the range Vector supports; higher values provide more compression but are slower."
		relevant_when: #"algorithm = "zstd" or algorithm = "gzip""#
		required:      true
		type: uint: {}
	}
}
