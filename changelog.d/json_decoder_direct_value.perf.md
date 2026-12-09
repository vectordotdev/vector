The `json` decoder now deserializes directly into Vector values, reducing CPU usage when decoding JSON payloads. Integers between 2^63 and 2^64 are now decoded as floats instead of strings.

authors: gwenaskell
