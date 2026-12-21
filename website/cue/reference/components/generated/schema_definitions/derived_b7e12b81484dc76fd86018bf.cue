package metadata

_schemaDefinitions: "derived::b7e12b81484dc76fd86018bf": object: options: max_size: {
	description: """
		The maximum size of the buffer on disk.

		Must be at least ~256 megabytes (268435488 bytes).
		"""
	required: true
	type: uint: unit: "bytes"
}
