package metadata

_schemaDefinitions: "codecs::decoding::format::gelf::GelfDeserializerOptions": object: options: {
	decompression: {
		description: """
			Configures the decompression of compressed frames on stream transports.

			Compressed frames are decompressed before parsing; set this to `None` to reject
			them. Does not apply with the `chunked_gelf` framing, which follows its own
			`framing.chunked_gelf.decompression` setting.
			"""
		required: false
		type: string: {
			default: "Auto"
			enum: {
				Auto: "Detect compression from the magic bytes and decompress before parsing."
				None: "Do not decompress; compressed messages are rejected as invalid JSON."
			}
		}
	}
	lossy: {
		description: """
			Determines whether to replace invalid UTF-8 sequences instead of failing.

			When true, invalid UTF-8 sequences are replaced with the [`U+FFFD REPLACEMENT CHARACTER`][U+FFFD].

			[U+FFFD]: https://en.wikipedia.org/wiki/Specials_(Unicode_block)#Replacement_character
			"""
		required: false
		type: bool: default: true
	}
	validation: {
		description: "Configures the decoding validation mode."
		required:    false
		type: string: {
			default: "strict"
			enum: {
				relaxed: """
					Uses more relaxed validation that skips strict GELF specification checks.

					This mode does not treat specification violations as errors, allowing the decoder
					to accept messages from sources that don't strictly follow the GELF spec.
					Spec'd numeric fields (`level`, `line`, `timestamp`) sent as JSON strings with
					numeric values (e.g. `"level": "6"`) are coerced to numbers, like the Graylog server.
					Duplicate JSON keys are accepted, the last value winning.
					"""
				strict: "Uses strict validation that closely follows the GELF spec."
			}
		}
	}
}
