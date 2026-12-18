package metadata

generated: components: transforms: remap: configuration: {
	drop_on_abort: {
		description: """
			Drops any event that is manually aborted during processing.

			If a VRL program is manually aborted (using [`abort`][vrl_docs_abort]) when
			processing an event, this option controls whether the original, unmodified event is sent
			downstream without any modifications or if it is dropped.

			Additionally, dropped events can potentially be diverted to a specially-named output for
			further logging and analysis by setting `reroute_dropped`.

			[vrl_docs_abort]: https://vector.dev/docs/reference/vrl/expressions/#abort
			"""
		required: false
		type: bool: default: true
	}
	drop_on_error: {
		description: """
			Drops any event that encounters an error during processing.

			Normally, if a VRL program encounters an error when processing an event, the original,
			unmodified event is sent downstream. In some cases, you may not want to send the event
			any further, such as if certain transformation or enrichment is strictly required. Setting
			`drop_on_error` to `true` allows you to ensure these events do not get processed any
			further.

			Additionally, dropped events can potentially be diverted to a specially named output for
			further logging and analysis by setting `reroute_dropped`.
			"""
		required: false
		type: bool: default: false
	}
	file: {
		description: """
			File path to the [Vector Remap Language][vrl] (VRL) program to execute for each event.

			If a relative path is provided, its root is the current working directory.

			[vrl]: https://vector.dev/docs/reference/vrl

			Exactly one of `source`, `file`, or `files` must be set.
			"""
		required:              false
		required_one_of:       ["source", "file", "files"]
		required_one_of_group: "program"
		type: string: {}
	}
	files: {
		description: """
			File paths to the [Vector Remap Language][vrl] (VRL) programs to execute for each event.

			If a relative path is provided, its root is the current working directory.

			[vrl]: https://vector.dev/docs/reference/vrl

			Exactly one of `source`, `file`, or `files` must be set.
			"""
		required:              false
		required_one_of:       ["source", "file", "files"]
		required_one_of_group: "program"
		type: array: items: type: string: {}
	}
	metric_edit_mode: {
		description: """
			How a program's edits to a metric apply.

			With `legacy`, each edit applies right away, and an edit that the metric doesn't support is
			ignored while the other edits still apply. With `atomic`, the edits are checked when the
			program ends: either all of them apply, or the program fails and none of them do. `atomic`
			also supports more edits, such as writing any value field except a sketch, and changing
			`.type` together with the new value.

			`legacy` is deprecated, and `atomic` will become the default in a future version.
			"""
		required: false
		type: string: {
			default: "legacy"
			enum: {
				atomic: """
					The edits are checked when the program ends. Either all of them apply, or the program fails
					and none of them do.
					"""
				legacy: """
					Each edit applies right away. An edit that the metric doesn't support is ignored, and the
					other edits still apply.
					"""
			}
		}
	}
	metric_tag_values: {
		description: """
			When set to `single`, metric tag values are exposed as single strings, the
			same as they were before this config option. Tags with multiple values show the last assigned value, and null values
			are ignored.

			When set to `full`, all metric tags are exposed as arrays of either string or null
			values.

			When set to `auto`, single-value tags are exposed as strings and multi-value tags as
			arrays. Writes follow the same convention -- assigning a string or null produces a
			single tag, assigning an array produces a multi-value tag. This preserves the
			underlying shape of metrics that mix single- and multi-value tags.

			With `metric_edit_mode` set to `atomic`, writes work the same way in every mode: assigning
			a string or null produces a single tag, and assigning an array produces a multi-value tag.
			"""
		required: false
		type: string: {
			default: "single"
			enum: {
				auto: """
					Tag values are exposed using their underlying shape: single-value tags as strings,
					multi-value tags as arrays. A length-1 array round-trips as a scalar; use `Full` to
					force array shape.
					"""
				full: "All tags are exposed as arrays of either string or null values."
				single: """
					Tag values are exposed as single strings, the same as they were before this config
					option. Tags with multiple values show the last assigned value, and null values
					are ignored.
					"""
			}
		}
	}
	reroute_dropped: {
		description: """
			Reroutes dropped events to a named output instead of halting processing on them.

			When using `drop_on_error` or `drop_on_abort`, events that are "dropped" are processed no
			further. In some cases, it may be desirable to keep the events around for further analysis,
			debugging, or retrying.

			In these cases, `reroute_dropped` can be set to `true` which forwards the original event
			to a specially-named output, `dropped`. The original event is annotated with additional
			fields describing why the event was dropped.
			"""
		required: false
		type: bool: default: false
	}
	source: {
		description: """
			The [Vector Remap Language][vrl] (VRL) program to execute for each event.

			[vrl]: https://vector.dev/docs/reference/vrl

			Exactly one of `source`, `file`, or `files` must be set.
			"""
		required:              false
		required_one_of:       ["source", "file", "files"]
		required_one_of_group: "program"
		type: string: {
			examples: [
				"""
					. = parse_json!(.message)
					.new_field = "new value"
					.status = to_int!(.status)
					.duration = parse_duration!(.duration, "s")
					.new_name = del(.old_name)
					"""
			]
			syntax: "vrl_program"
		}
	}
	timezone: {
		description: """
			The name of the timezone to apply to timestamp conversions that do not contain an explicit
			time zone.

			This overrides the [global `timezone`][global_timezone] option. The time zone name may be
			any name in the [TZ database][tz_database], or `local` to indicate system local time.

			[global_timezone]: https://vector.dev/docs/reference/configuration//global-options#timezone
			[tz_database]: https://en.wikipedia.org/wiki/List_of_tz_database_time_zones
			"""
		required: false
		type: string: examples: ["local", "America/New_York", "EST5EDT"]
	}
}
