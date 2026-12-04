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

				[Metric events](\(urls.vector_metric)) have a fixed shape, so VRL edits a draft of the metric. While the
				program runs, it can assign or delete any field, and reading a field returns what the program last wrote
				to it, or `null` for a field that doesn't exist. When the program finishes, the metric must match the
				[metric data model](\(urls.vector_metric)). If it does, all its edits apply together. If it doesn't, none
				of them apply, and the event is handled like any other runtime error: by default it's forwarded
				unchanged, and `drop_on_error` and `reroute_dropped` work as usual.

				Only the fields that the program changed are checked, and a field that ends up with its original value
				is left alone. Data that VRL doesn't see, such as the bins of a sketch or the other values of a
				multi-value tag, is kept.

				These fields can change:

				* `name`, and `kind`, which is `absolute` or `incremental`.
				* `namespace`, `timestamp`, `interval_ms`, and `tags`, which can also be deleted with `del()`.
				  `timestamp` must be a [VRL timestamp](\(urls.vrl_expressions)/#timestamp), and `interval_ms` an
				  integer from 1 to `4294967295`. Tag values must be strings or `null`, or arrays of them unless
				  `metric_tag_values` is `single`.
				* `type`, only between `counter` and `gauge`. The value moves to the field of the new type, so after
				  `.type = "counter"`, the program reads it at `.counter.value`, unless the program already set
				  `.counter.value`.
				* The value of a counter or a gauge, and the samples of a distribution. See
				  [Metric Values](#metric-values).

				A field that the metric doesn't have reads as `null`, and writing that back changes nothing, as in
				`.tags = .tags` on a metric without tags. Setting a field that the metric has to `null` is invalid, so use
				`del()` to remove it.

				With `metric_tag_values: single`, `.tags` doesn't show tags without a value, and shows only the last value
				of a tag with several. Assigning an object to `.tags` replaces the tags that it shows and keeps the others.
				`del(.tags.<name>)` removes that tag even if `.tags` doesn't show it, and `del(.tags)` removes every tag.

				Fields that aren't part of a metric, such as one that a program shared with logs sets, can be used while
				the program runs and are dropped from the output. A typo in a top-level field, such as `.tag.env`, is
				dropped the same way, without an error. An unknown field inside a known one, such as `.gauge.vaue`,
				makes the metric invalid.
				"""
		}
		metric_values: {
			title: "Metric Values"
			body: """
				A metric's value is available only under the field for its current type, and the fields for other types
				read as `null`. For example, `.gauge.value` holds the value of a gauge, and `.counter` is `null` for a
				gauge. Reading the whole event with `.` also includes the value field. The fields match the JSON encoding
				of metrics that `vector tap` shows:

				* `.counter.value` and `.gauge.value`.
				* `.set.values`, an array of strings.
				* `.distribution.samples`, an array of `{value, rate}` objects, and `.distribution.statistic`, which is
				  `histogram` or `summary`.
				* `.aggregated_histogram.buckets`, an array of `{upper_limit, count}` objects, plus
				  `.aggregated_histogram.count` and `.aggregated_histogram.sum`. `sum` is left out when it isn't set, so
				  `exists(.aggregated_histogram.sum)` is `false`.
				* `.aggregated_summary.quantiles`, an array of `{quantile, value}` objects, plus
				  `.aggregated_summary.count` and `.aggregated_summary.sum`.
				* `.sketch.count`, `.sketch.min`, `.sketch.max`, `.sketch.sum`, and `.sketch.avg`. The bins aren't
				  exposed.

				For some types, the field name differs from the value of `type`. For example, an aggregated histogram
				reports `aggregated histogram` in `.type`.

				The value of a counter or a gauge can be set to an integer or a float, for example, `.gauge.value = 100`.
				The samples of a distribution can be set to an array of objects with exactly two fields, `value` (an
				integer or a float) and `rate` (an integer from 1 to `4294967295`), whose rates add up to at most
				`4294967295`. An empty array removes all samples. The metric stores floats, so integers larger than
				`9007199254740992` (2^53) in absolute value might be rounded, but the program reads back what it wrote:
				after `.gauge.value = 100`, `.gauge.value` is the integer `100`. The other values, and
				`.distribution.statistic`, are read-only.

				Two kinds of numbers need special handling in VRL:

				* VRL floats can't represent NaN, so a NaN value reads as the string `"NaN"`, and assigning `"NaN"` to
				  the value of a counter, a gauge, or a distribution sample sets it to NaN. Infinities read as floats,
				  but `encode_json` writes them as `null`.
				* VRL integers are signed 64-bit, so a count larger than `9223372036854775807` reads as a string with
				  the exact decimal value.

				The type of a metric's value is known only at runtime, so use `float!` to assert that it's a float before
				using it in arithmetic, for example, `float!(.gauge.value) * 100`. `float!` fails on a NaN value because
				NaN reads as the string `"NaN"`.

				`unnest` copies the rest of the event into each row. On a metric event, the rest of the event includes the
				value. With `metric_tag_values: full`, `.tags.region` is an array, so on a distribution
				`unnest!(.tags.region)` copies every sample into every row. If the program only needs the tags, unnest a
				local copy instead, for example, `tag_view = {"tags": .tags}; rows = unnest!(tag_view.tags.region)`.

				Counter, gauge, and sample values read from a metric are floats. The `==` operator treats `123` and
				`123.0` as equal, but `assert_eq!` doesn't, so use float literals in assertions, for example,
				`assert_eq!(.gauge.value, 123.0)`.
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
