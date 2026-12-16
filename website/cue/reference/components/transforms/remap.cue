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
				program runs, it's a plain object: reads, assignments, and `del()` work as they do on a log event, and a field
				that the metric doesn't have reads as `null`. When the program ends, Vector reads the object back into the
				metric:

				Field | Required | Value
				:-----|:---------|:------------------------------
				`name` | Yes | A string.
				`kind` | Yes | `absolute` or `incremental`.
				`namespace` | No | A string.
				`timestamp` | No | A [VRL timestamp](\(urls.vrl_expressions)/#timestamp).
				`interval_ms` | No | An integer from 1 to `4294967295`. A float is truncated.
				`tags` | No | An object of tag values, described below.
				`type` | No | `counter`, `gauge`, `set`, `distribution`, `aggregated histogram`, `aggregated summary`, or `agent dd sketch`, or the name of a value field, such as `aggregated_histogram`. If `type` is missing, the type comes from the only value field.
				Value field | Yes | The value, under the field for the metric's type, such as `gauge`. See Metric Values.

				Outside of `tags`, `null` means the same as a missing field: a missing optional field is removed, and a missing
				required field is an error. Any other field is an error, and so is a `.` that isn't an object. Only the final
				object counts, so a program can add a temporary field and delete it before it ends. Strings that aren't valid
				UTF-8 are converted with replacement characters.

				A tag value is a string, `null` for a bare tag, or an array of strings and nulls for a tag with several values.
				A program can write these with any `metric_tag_values` setting, which only changes how tags read. Assigning one
				tag, such as `.tags.env = "prod"`, sets that tag and leaves the others as they are, and `del(.tags.env)` removes
				it. Assigning `.tags` replaces all tags. Assigning `.` replaces the tags only if the tags in the new object differ
				from the ones that the program reads, so `. = merge(., {"name": "x"})` keeps them, and
				`. = merge(., {"tags": {"env": "prod"}})` replaces them.

				With `metric_tag_values: single`, a program doesn't read every tag: a tag with several values reads as its last
				string, and a bare tag isn't shown. Then `.tags = .tags` keeps one value per tag and removes bare tags. To read
				every tag and write it back, use `auto` or `full`.

				If the object isn't a valid metric when the program ends, the program fails with an error that names the field,
				such as `invalid metric at .gauge.value: expected a number or "NaN", got "abc"`, and the metric keeps all its
				original data. `remap` handles the error like other runtime errors.
				"""
		}
		metric_values: {
			title: "Metric Values"
			body: """
				A metric's value is under the field for its type. For example, `.gauge.value` holds the value of a gauge, and
				`.counter` is `null` for a gauge. Reading the whole event with `.` also includes the value field.

				The value fields match the JSON encoding of metrics that `vector tap` shows. For some metric types, these names
				differ from the value of `type`. For example, an aggregated histogram reports `aggregated histogram` in `.type` but
				holds its count at `.aggregated_histogram.count`.

				Field | Value
				:-----|:------------------------------
				`counter`, `gauge` | `{"value": number}`
				`set` | `{"values": [string]}`
				`distribution` | `{"samples": [{"value": number, "rate": integer}], "statistic": "histogram" or "summary"}`. Each rate is at least 1, and the rates add up to at most `4294967295`.
				`aggregated_histogram` | `{"buckets": [{"upper_limit": number, "count": count}], "count": count, "sum": number}`. `sum` is optional. When it isn't set, it's left out, so it reads as `null` and `exists(.aggregated_histogram.sum)` is `false`.
				`aggregated_summary` | `{"quantiles": [{"quantile": number, "value": number}], "count": count, "sum": number}`. Each quantile is from 0 to 1.
				`sketch` | Summary statistics only: `count`, `min`, `max`, `sum`, and `avg`. A sketch can't be changed.

				A number is an integer, a float, or `"NaN"`. A count is an integer from 0 to `18446744073709551615`, or a decimal
				string in that range. These objects can't have other fields.

				A program can change any value field except `sketch`, for example, `.gauge.value = 100` or
				`.distribution.samples = [{"value": 2.5, "rate": 1}]`. Until the program ends, it reads back what it wrote, such
				as `100`. Counter, gauge, and sample values are stored as floats, so integers larger than `9007199254740992`
				(2^53) in absolute value might be rounded.

				To change the type, set `.type` and write the value of the new type. For example, this turns a gauge into a
				distribution with one sample:

				```vrl
				.type = "distribution"
				.distribution = {"statistic": "histogram", "samples": [{"value": .gauge.value, "rate": 1}]}
				```

				The field of the original type can stay only if it still holds the original value. A counter and a gauge hold
				their value the same way, so `.type = "counter"` alone turns a gauge into a counter with the same value, and
				`.type = "gauge"` turns a counter into a gauge. A metric can't be changed into a sketch.

				A value that the program doesn't change keeps its original data, including what VRL can't show, such as the exact
				NaN that Prometheus uses to mark stale samples. Vector compares each value with the one that the program started
				with, and each array as a whole: an array that the program changes in any way, such as the rate of one sample, is
				read back from the object, so the NaNs in it become plain NaNs. Only changed values are checked, so a metric from a
				source that doesn't follow every rule above, such as a quantile above 1, can still have its tags or its `count`
				changed.

				Two kinds of numbers need special handling in VRL:

				* VRL floats can't represent NaN, so a NaN value reads as the string `"NaN"`. Infinities read as
				  floats, but `encode_json` writes them as `null`.
				* VRL integers are signed 64-bit, so a count larger than `9223372036854775807` reads as a string with
				  the exact decimal value.

				The type of a metric's value is known only at runtime, so use `float!` to assert that it's a float before
				using it in arithmetic, for example, `float!(.gauge.value) * 100`. `float!` fails on a NaN value because
				NaN reads as the string `"NaN"`, so check for it first. For example, this doubles the value and leaves a NaN as
				it is:

				```vrl
				if .gauge.value != "NaN" {
				  .gauge.value = float!(.gauge.value) * 2
				}
				```

				`unnest` copies the rest of the event into each row. On a metric event, the rest of the event includes the
				value. With `metric_tag_values: full`, `.tags.region` is an array, so on a distribution
				`unnest!(.tags.region)` copies every sample into every row. If the program only needs the tags, unnest a
				local copy instead, for example, `tag_view = {"tags": .tags}; rows = unnest!(tag_view.tags.region)`.

				Counter, gauge, and sample values read as floats. The `==` operator treats `123` and `123.0` as equal, but
				`assert_eq!` doesn't, so use float literals in assertions, for example, `assert_eq!(.gauge.value, 123.0)`.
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
