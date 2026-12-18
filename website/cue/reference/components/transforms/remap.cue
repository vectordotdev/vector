package metadata

components: transforms: "remap": {
	title: "Remap"

	description: """
		This is the recommended transform for parsing, shaping, and transforming data in Vector. It implements the
		[Vector Remap Language](\(urls.vrl_reference)) (VRL), an expression-oriented language designed for processing
		observability data (logs and metrics) in a safe and performant manner.

		Please refer to the [VRL reference](\(urls.vrl_reference)) when writing VRL scripts.
		"""

	classes: {
		development:   "stable"
		egress_method: "stream"
		stateful:      false
	}

	features: {
		program: {
			runtime: {
				name:    "Vector Remap Language (VRL)"
				url:     urls.vrl_reference
				version: null
			}
		}
	}

	support: {
		requirements: []
		warnings:     []
	}

	configuration: generated.components.transforms.remap.configuration

	input: {
		logs: true
		metrics: {
			counter:      true
			distribution: true
			gauge:        true
			histogram:    true
			set:          true
			summary:      true
		}
		traces: true
	}

	output: {
		logs: "": {
			description: "The modified input `log` event."
		}
		metrics: "": {
			description: "The modified input `metric` event."
		}
		traces: "": {
			description: "The modified input `trace` event."
		}
	}

	examples: [
		for k, v in remap.examples if v.raises == _|_ {
			{
				title: v.title
				configuration: source: v.source
				input:  v.input
				output: v.output
			}
		},
	]

	how_it_works: {
		remap_language: {
			title: "Vector Remap Language"
			body: #"""
				The Vector Remap Language (VRL) is a restrictive, fast, and safe language we
				designed specifically for mapping observability data. It avoids the need to
				chain together many fundamental Vector transforms to accomplish rudimentary
				reshaping of data.

				The intent is to offer the same robustness of full language runtime (ex: Lua)
				without paying the performance or safety penalty.

				Learn more about Vector's Remap Language in the
				[Vector Remap Language reference](\#(urls.vrl_reference)).
				"""#
		}
		event_data_model: {
			title: "Event Data Model"
			body: """
				You can use the remap transform to handle all event types (log, metric, trace).
				The `remap` transform cannot convert from one event type to another, the input type must match the output type.
				For example, a log event can only be remap-ed and outputted as a log event and cannot be converted to a metric.

				For converting from one type to another, please see [Log to Metric](\(urls.vector_log_to_metric_transform)) and
				[Metric to Log](\(urls.vector_metric_to_log_transform)) transforms.

				Log events in the `remap` transform correspond directly to Vector's [log schema](\(urls.vector_log)),
				which means that the transform has access to the whole event and no restrictions on how the event can be
				modified.

				A [metric event](\(urls.vector_metric)) is the object that `vector tap` shows, plus a `type` field. While the
				program runs, you can read, assign, and delete its fields like a log event's. When the program ends, Vector turns
				the object back into a metric, so it must look like this:

				Field | Required | Value
				:-----|:---------|:------------------------------
				`name` | Yes | A string.
				`kind` | Yes | `absolute` or `incremental`.
				`namespace` | No | A string.
				`timestamp` | No | A [VRL timestamp](\(urls.vrl_expressions)/#timestamp).
				`interval_ms` | No | An integer from 1 to `4294967295`.
				`tags` | No | An object of tags, described below.
				`type` | No | The metric type, such as `counter` or `aggregated histogram`. Defaults to the type of the value field.
				Value field | Yes | The value, under the field for the metric's type, such as `gauge`. See Metric Values.

				`null` counts as a missing field. Other fields are errors, but only the final object is checked, so a temporary
				field is fine if you delete it before the program ends.

				Tags work like this:

				* `.tags.env = "prod"` sets one tag and keeps the others, and `del(.tags.env)` removes it.
				* `.tags = {"env": "prod"}` replaces all tags.
				* `. = merge(., {"name": "x"})` keeps the tags. Assigning `.` changes the tags only if the new object has
				  different ones.
				* A tag value is a string, `null` for a bare tag, or an array for a tag with several values. You can write any of
				  these whatever `metric_tag_values` is set to.

				With `metric_tag_values: single`, the program doesn't see bare tags or every value of a multi-value tag, so
				`.tags = .tags` loses them. Use `auto` or `full` to keep them.

				If the object isn't a valid metric, the program fails with an error that names the field, such as
				`invalid metric at .gauge.value: expected a number or "NaN", got "abc"`, and the metric is left unchanged.
				`remap` handles this like any other runtime error.
				"""
		}
		metric_values: {
			title: "Metric Values"
			body: """
				A metric's value is under the field for its type, such as `.gauge.value`. The fields for other types read as
				`null`. These field names match what `vector tap` shows, so they can differ from `.type`: an aggregated histogram
				has `.type` set to `aggregated histogram`, and its value is under `.aggregated_histogram`.

				Field | Value
				:-----|:------------------------------
				`counter`, `gauge` | `{"value": number}`
				`set` | `{"values": [string]}`
				`distribution` | `{"samples": [{"value": number, "rate": integer}], "statistic": "histogram" or "summary"}`. Each rate is at least 1, and the rates add up to at most `4294967295`.
				`aggregated_histogram` | `{"buckets": [{"upper_limit": number, "count": count}], "count": count, "sum": number}`. `sum` is optional, and reads as `null` when it isn't set.
				`aggregated_summary` | `{"quantiles": [{"quantile": number, "value": number}], "count": count, "sum": number}`. Each quantile is from 0 to 1.
				`sketch` | Read-only summary statistics: `count`, `min`, `max`, `sum`, and `avg`.

				A number is an integer, a float, or `"NaN"`. A count is a non-negative integer.

				You can change any value except a sketch, for example, `.gauge.value = 100`. Counter, gauge, and sample values
				are stored as floats, so integers above `9007199254740992` (2^53) might be rounded.

				To change the type, set `.type` and write the new value field. For example, this turns a gauge into a
				distribution:

				```vrl
				.type = "distribution"
				.distribution = {"statistic": "histogram", "samples": [{"value": .gauge.value, "rate": 1}]}
				```

				The old value field is dropped if you leave it unchanged. Between counters and gauges, setting `.type` is enough,
				for example, `.type = "counter"`. A metric can't be changed into a sketch.

				Values that you don't change keep their exact original data, including the NaN that Prometheus uses to mark
				stale samples.

				Two kinds of numbers need special handling in VRL:

				* VRL floats can't represent NaN, so a NaN value reads as the string `"NaN"`. Infinities read as
				  floats, but `encode_json` writes them as `null`.
				* VRL integers are signed 64-bit, so a count larger than `9223372036854775807` reads as a string with
				  the exact decimal value.

				The type of a metric's value is known only at runtime, so use `float!` to assert that it's a float before
				using it in arithmetic, for example, `float!(.gauge.value) * 100`. `float!` fails on a NaN value because
				NaN reads as the string `"NaN"`, so check for it first:

				```vrl
				if .gauge.value != "NaN" {
				  .gauge.value = float!(.gauge.value) * 2
				}
				```

				`unnest` copies the rest of the event into each row. On a metric event, the rest of the event includes the
				value. With `metric_tag_values: full`, `.tags.region` is an array, so on a distribution
				`unnest!(.tags.region)` copies every sample into every row. If the program only needs the tags, unnest a
				local copy instead, for example, `tag_view = {"tags": .tags}; rows = unnest!(tag_view.tags.region)`.

				Counter, gauge, and sample values read as floats, but a value that the program assigned reads as assigned
				until the program ends. For example, after `.gauge.value = 100`, `.gauge.value` reads as `100`, and the metric
				stores `100.0`. The `==` operator treats `100` and `100.0` as equal, but `assert_eq!` doesn't.
				"""
		}
		lazy_event_mutation: {
			title: "Lazy Event Mutation"
			body: #"""
				When you make changes to an event through VRL's path assignment syntax, the change
				isn't immediately applied to the actual event. If the program fails to run to
				completion, any changes made until that point are dropped and the event is kept in
				its original state.

				If you want to make sure your event is changed as expected, you have to rewrite
				your program to never fail at runtime (the compiler can help you with this).

				Alternatively, if you want to ignore/drop events that caused the program to fail,
				you can set the `drop_on_error` configuration value to `true`.

				Learn more about runtime errors in the [Vector Remap Language
				reference](\#(urls.vrl_runtime_errors)).
				"""#
		}
		emitting_multiple_events: {
			title: "Emitting multiple log events"
			body: #"""
				Multiple log events can be emitted from remap by assigning an array to the root path
				`.`. One log event is emitted for each input element of the array.

				If any of the array elements isn't an object, a log event is created that uses the
				element's value as the `message` key. For example, `123` is emitted as:

				```json
				{
				  "message": 123
				}
				```
				"""#
		}
	}

	outputs: [
		components._default_output,
		{
			name: "dropped"
			description: """
				This transform also implements an additional `dropped` output. When the
				`drop_on_error` or `drop_on_abort` configuration values are set to `true`
				and `reroute_dropped` is also set to `true`, events that result in runtime
				errors or aborts will be dropped from the default output stream and sent to
				the `dropped` output instead. For a transform component named `foo`, this
				output can be accessed by specifying `foo.dropped` as the input to another
				component. Events sent to this output will be in their original form,
				omitting any partial modification that took place before the error or abort.
				"""
		},
	]
}
