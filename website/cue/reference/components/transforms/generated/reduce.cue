package metadata

generated: components: transforms: reduce: configuration: {
	concurrency: {
		description: """
			The number of parallel tasks (shards) that reduce events. Each shard reduces its own
			subset of groups.

			Groups are distributed across tasks by hashing their `group_by` values, so all events of a
			group are always reduced by the same task, in arrival order. Only the order of output events
			across different groups can differ from the input order.

			This option has no effect when `group_by` is empty, because all events then belong to a
			single group that one task reduces. The maximum value is `128`.

			When `expire_after_ms` and `end_every_period_ms` are at least 100 milliseconds, events
			reach their task in batches, so an event can arrive up to 5 milliseconds later than with a
			single task. Near either timeout, this can change which events end up in a group: for
			example, with `expire_after_ms: 100` and `flush_period_ms: 1`, an event arriving 98
			milliseconds after the previous one of its group can still start a new group. Below 100
			milliseconds, events are sent to their task without batching.
			"""
		required: false
		type: uint: default: 1
	}
	end_every_period_ms: {
		description: """
			If supplied, every time this interval elapses for a given grouping, the reduced value
			for that grouping is flushed. Checked every `flush_period_ms`.
			"""
		required: false
		type: uint: {}
	}
	ends_when: {
		description: """
			A condition used to distinguish the final event of a transaction.

			If this condition resolves to `true` for an event, the current transaction is immediately
			flushed with this event.
			"""
		required: false
		type: condition: {}
	}
	expire_after_ms: {
		description: """
			The maximum period of time to wait after the last event is received, in milliseconds, before
			a combined event should be considered complete.
			"""
		required: false
		type: uint: {
			default: 30000
			unit:    "milliseconds"
		}
	}
	flush_period_ms: {
		description: "The interval to check for and flush any expired events, in milliseconds."
		required:    false
		type: uint: {
			default: 1000
			unit:    "milliseconds"
		}
	}
	group_by: {
		description: """
			An ordered list of fields by which to group events.

			Each group with matching values for the specified keys is reduced independently, allowing
			you to keep independent event streams separate. Note that each field specified, will be reduced
			with the default merge strategy based on its type unless a merge strategy is explicitly defined
			in `merge_strategies`.

			This field is optional and when not specified, all events are reduced in a single group.

			For example, if `group_by = ["host", "region"]`, then all incoming events that have the same
			host and region are grouped together before being reduced.
			"""
		required: false
		type: array: {
			default: []
			items: type: string: examples: ["request_id", "user_id", "transaction_id"]
		}
	}
	max_events: {
		description: "The maximum number of events to group together."
		required:    false
		type: uint: {}
	}
	merge_strategies: {
		description: """
			A map of field names to custom merge strategies.

			For each field specified, the given strategy is used for combining events rather than
			the default behavior.

			The default behavior is as follows:

			- The first value of a string field is kept and subsequent values are discarded.
			- For timestamp fields the first is kept and a new field `[field-name]_end` is added with
			  the last received timestamp value.
			- Numeric values are summed.
			- For nested paths, the field value is retrieved and then reduced using the default strategies mentioned above (unless explicitly specified otherwise).
			"""
		required: false
		type: object: options: "*": {
			description: "Strategies for merging events."
			required:    true
			type: string: enum: {
				array:          "Append each value to an array."
				concat:         "Concatenate each string value, delimited with a space."
				concat_newline: "Concatenate each string value, delimited with a newline."
				concat_raw:     "Concatenate each string, without a delimiter."
				discard:        "Discard all but the first value found."
				flat_unique:    "Create a flattened array of all unique values."
				longest_array:  "Keep the longest array seen."
				max:            "Keep the maximum numeric value seen."
				min:            "Keep the minimum numeric value seen."
				retain: """
					Discard all but the last value found.

					Works as a way to coalesce by not retaining `null`.
					"""
				shortest_array: "Keep the shortest array seen."
				sum:            "Sum all numeric values."
			}
		}
	}
	starts_when: {
		description: """
			A condition used to distinguish the first event of a transaction.

			If this condition resolves to `true` for an event, the previous transaction is flushed
			(without this event) and a new transaction is started.
			"""
		required: false
		type: condition: {}
	}
}
