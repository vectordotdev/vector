package metadata

generated: components: sources: redis: configuration: {
	data_type: {
		description: "The Redis data type (`list`, `channel` or `slowlog`) to use."
		required:    false
		type: string: {
			default: "list"
			enum: {
				channel: """
					The `channel` data type.

					This is based on Redis' Pub/Sub capabilities.
					"""
				list: "The `list` data type."
				slowlog: """
					Poll the server-wide slow log with `SLOWLOG GET`, without clearing it.

					The first poll emits up to `slowlog.count` recent entries, oldest first. Later polls
					emit newer IDs. The cursor is in memory, so restarting Vector can replay entries.
					An empty log or a lower latest ID starts a new sequence. Redis restarts with
					overlapping IDs can go undetected and cause missed entries. Entries outside the
					requested window or evicted by Redis between polls are lost.

					Each poll has a 30-second deadline. On timeout the next poll reconnects.
					Each event includes `id`, `duration_us` and the `command` name. The Redis entry
					time is stored in `timestamp` in the Vector namespace. In the legacy namespace
					it uses `log_schema.timestamp_key`, including metadata paths such as
					`%event_time`. Disabling that key omits the timestamp. Event paths that
					start with `id`, `duration_us` or `command` would overwrite slow log fields
					and are rejected. Metadata paths must start with a named field other
					than `vector`. Vector uses `%vector` to identify its log namespace.
					The same rules apply to `log_schema.source_type_key`. Its path must not
					overwrite the timestamp or require a different container at a shared
					prefix. Use either absolute or end-relative indexes in a shared array.
					Arguments, keys and client details are discarded. The `key`, `redis_key`,
					`framing` and `decoding` options do not apply.
					"""
			}
		}
	}
	decoding: {
		description: """
			Configures how events are decoded from raw bytes. Note some decoders can also determine the event output
			type (log, metric, trace).
			"""
		required: false
		type:     _schemaDefinitions["derived::codecs::decoding::DeserializerConfig::185fc3d66caef78f8b28ff32"]
	}
	framing: {
		description: """
			Framing configuration.

			Framing handles how events are separated when encoded in a raw byte form, where each event is
			a frame that must be prefixed, or delimited, in a way that marks where an event begins and
			ends within the byte stream.
			"""
		required: false
		type:     _schemaDefinitions["derived::codecs::decoding::FramingConfig::2a4f9b813a8f495175f80ccf"]
	}
	key: {
		description:   "The Redis key to read messages from. Required and nonempty for lists and channels."
		required:      false
		required_when: #"data_type != "slowlog""#
		type: string: {
			default: ""
			examples: [
				"vector"
			]
		}
	}
	list: {
		description: "Options for the Redis `list` data type."
		required:    false
		type: object: options: {
			batch_size: {
				description: """
					The maximum number of entries to read from the list per batch.

					The source blocks until at least one entry is available, then reads up to `batch_size - 1`
					more without waiting, so each batch costs two Redis commands (a blocking pop and a counted
					pop) and batches only fill up when entries are queued. Values greater than
					`1` use the `count` argument of `LPOP`/`RPOP`, which requires Redis 6.2 or newer. Older
					servers reject it; the source then logs a warning and reads one entry at a time.

					Entries are removed from the list as they are read, so up to `batch_size` entries can be
					lost if Vector stops unexpectedly before they are processed.
					"""
				required: false
				type: uint: {
					default:  1
					examples: [100]
				}
			}
			method: {
				description: "Method for getting events from the `list` data type."
				required:    true
				type: string: enum: {
					lpop: "Pop messages from the head of the list."
					rpop: "Pop messages from the tail of the list."
				}
			}
		}
	}
	redis_key: {
		description: """
			Sets the name of the log field to use to add the key to each event.

			The value is the Redis key that the event was read from.

			By default, this is not set and the field is not automatically added.
			"""
		required: false
		type: string: examples: ["redis_key"]
	}
	slowlog: {
		description: "Options for the Redis `slowlog` data type."
		required:    false
		type: object: options: {
			count: {
				description: "Maximum number of recent entries requested per poll. Defaults to 128."
				required:    false
				type: uint: default: 128
			}
			interval_secs: {
				description: "Seconds to wait after each poll, including failed polls. Defaults to 5."
				required:    false
				type: uint: default: 5
			}
		}
	}
	url: {
		description: """
			The Redis URL to connect to.

			The URL must take the form of `protocol://server:port/db` where the `protocol` can either be `redis` or `rediss` for connections secured using TLS.
			"""
		required: true
		type: string: examples: ["redis://127.0.0.1:6379/0"]
	}
}
