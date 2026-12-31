package metadata

components: transforms: tag_cardinality_limit: {
	title: "Tag Cardinality Limit"

	description: """
		Limits the cardinality of tags on metric events, protecting against
		accidental high cardinality usage that can commonly disrupt the stability
		of metrics storages.

		The default behavior is to drop the tag from incoming metrics when the configured
		limit would be exceeded. Note that this is usually only useful when applied to
		incremental counter metrics and can have unintended effects when applied to other
		metric types. The default action to take can be modified with the
		`limit_exceeded_action` option.
		"""

	classes: {
		development:   "beta"
		egress_method: "stream"
		stateful:      true
	}

	features: filter: {}

	support: {
		requirements: []
		warnings:     []
	}

	// TODO: It'd be nice to have a way to define the description of the enum tag field on the Rust
	// side and propagate it forward, since this is a common pattern that gets used.
	configuration: generated.components.transforms.tag_cardinality_limit.configuration & {
		mode: description: "Controls the approach taken for tracking tag cardinality."
	}

	input: {
		logs: false
		metrics: {
			counter:      true
			distribution: true
			gauge:        true
			histogram:    true
			set:          true
			summary:      true
		}
		traces: false
	}

	output: metrics: "": description: "The modified input `metric` event."

	examples: [
		{
			title: "Drop high-cardinality tag"
			notes: """
				In this example we'll demonstrate how to drop a
				high-cardinality tag named `user_id`. Notice that the
				second metric's `user_id` tag has been removed. That's
				because it exceeded the `value_limit`.
				"""
			configuration: {
				value_limit:           1
				limit_exceeded_action: "drop_tag"
			}
			input: [
				{
					metric: {
						kind: "incremental"
						name: "logins"
						counter: value: 2.0
						tags: user_id:  "user_id_1"
					}
				},
				{
					metric: {
						kind: "incremental"
						name: "logins"
						counter: value: 2.0
						tags: user_id:  "user_id_2"
					}
				},
			]
			output: [
				{
					metric: {
						kind: "incremental"
						name: "logins"
						counter: value: 2.0
						tags: user_id:  "user_id_1"
					}
				},
				{
					metric: {
						kind: "incremental"
						name: "logins"
						counter: value: 2.0
						tags: {}
					}
				},
			]
		},
	]

	how_it_works: {
		intended_usage: {
			title: "Intended Usage"
			body: """
				This transform is intended to be used as a protection mechanism to prevent
				upstream mistakes. Such as a developer accidentally adding a `request_id`
				tag. When this is happens, it is recommended to fix the upstream error as soon
				as possible. This is because Vector's cardinality cache is held in memory and it
				will be erased when Vector is restarted. This will cause new tag values to pass
				through until the cardinality limit is reached again. For normal usage this
				should not be a common problem since Vector processes are normally long-lived.
				"""
		}

		memory_utilization: {
			title: "Failed Parsing"
			body: """
				This transform stores in memory a copy of the key for every tag on every metric
				event seen by this transform.  In mode `exact`, a copy of every distinct
				value *for each key* is also kept in memory, until `value_limit` distinct values
				have been seen for a given key, at which point new values for that key will be
				rejected.  So to estimate the memory usage of this transform in mode `exact`
				you can use the following formula:

				```text
				(number of distinct field names in the tags for your metrics * average length of
				the field names for the tags) + (number of distinct field names in the tags of
				your metrics * `value_limit` * average length of the values of tags for your
				metrics)
				```

				Mode `exact_fingerprint` behaves like `exact` but stores an 8-byte hash of each
				value instead of the value itself, so use the same formula with `8` in place of
				the average tag value length.

				In mode `probabilistic`, rather than storing all values seen for each key, each
				distinct key has a bloom filter which can probabilistically determine whether
				a given value has been seen for that key.  The formula for estimating memory
				usage in mode `probabilistic` is:

				```text
				(number of distinct field names in the tags for your metrics * average length of
				the field names for the tags) + (number of distinct field names in the tags of
				-your metrics * `cache_size_per_key`)
				```

				The `cache_size_per_key` option controls the size of the bloom filter used
				for storing the set of acceptable values for any single key. The larger the
				bloom filter the lower the false positive rate, which in our case means the less
				likely we are to allow a new tag value that would otherwise violate a
				configured limit. If you want to know the exact false positive rate for a given
				`cache_size_per_key` and `value_limit`, there are many free on-line bloom filter
				calculators that can answer this. The formula is generally presented in terms of
				'n', 'p', 'k', and 'm' where 'n' is the number of items in the filter
				(`value_limit` in our case), 'p' is the probability of false positives (what we
				want to solve for), 'k' is the number of hash functions used internally, and 'm'
				is the number of bits in the bloom filter. You should be able to provide values
				for just 'n' and 'm' and get back the value for 'p' with an optimal 'k' selected
				for you.   Remember when converting from `value_limit` to the 'm' value to plug
				into the calculator that `value_limit` is in bytes, and 'm' is often presented
				in bits (1/8 of a byte).
				"""
		}

		restarts: {
			title: "Restarts"
			body: """
				This transform's cache is held in memory, and therefore, restarting Vector
				will reset the cache. This means that new values will be passed through until
				the cardinality limit is reached again. See [intended usage](#intended-usage)
				for more info.
				"""
		}

		ttl: {
			title: "TTL (sliding-window cardinality)"
			body: """
				By default, the cardinality cache grows monotonically — every distinct value
				ever accepted for a tag occupies a slot under `value_limit` until Vector restarts.
				Setting `ttl_secs` turns the cache into a *sliding window*: any tag value not
				accepted within that many seconds is dropped, freeing room for fresh values.

				This is useful when the downstream system bills or pages on a rolling
				unique-series window (e.g. Datadog computes custom-metric cardinality on a
				1-hour p95). A monotonic cache will eventually saturate at `value_limit` and
				start rejecting legitimate new values long after the old ones have aged out
				of the billing window.

				```yaml
				type: tag_cardinality_limit
				value_limit: 500
				mode: probabilistic
				cache_size_per_key: 5120
				ttl_secs: 3600       # match the Datadog billing window
				ttl_generations: 4   # eviction granularity = 15 min
				```

				**Refresh on accepted sightings**: every cache hit on an *accepted* event
				(not just inserts) extends the value's lease. Continuously-accepted values
				stay in the cache indefinitely; only values that go silent for longer than
				`ttl_secs` are evicted. With `limit_exceeded_action: drop_event`, rejected
				events do not refresh leases — the pre-check uses a non-refreshing
				membership test, and the record pass runs only when the whole event is kept.
				A value present on every incoming event can therefore still expire if those
				events are dropped because another tag is over limit. Size the TTL around
				the active accepted set, not raw event volume.

				**Mode interaction**:

				- `mode: exact` — every value carries a precise last-accepted timestamp.
				  Eviction is exact to within roughly `ttl_secs / ttl_generations`.
				  `ttl_generations` controls only the sweep cadence in exact mode.
				- `mode: exact_fingerprint` — **not supported**. This mode stores only
				  64-bit hashes, with nowhere to record when a value was last accepted, so
				  nothing could ever expire. Setting `ttl_secs` here is a configuration
				  error rather than a silently ignored setting. Use `mode: exact` if you
				  need TTL with per-value precision.
				- `mode: probabilistic` — the underlying bloom filter is split into
				  rolling shards: the effective `ttl_generations` covering the window
				  plus one currently being written, so memory cost rises to
				  `(effective ttl_generations + 1) * cache_size_per_key` per (metric,
				  tag-key) pair. Lookup cost grows the same way: a cache miss, or a
				  hit that lives only in an older shard, checks every shard and hashes
				  the tag value each time. The effective generation count is therefore
				  limited to 16 in this mode. A higher `ttl_generations` is rejected
				  when `ttl_secs` is long enough to honor it; a shorter `ttl_secs`
				  clamps the count first (slices are at least 1s) and the limit
				  applies to the clamped count. `exact` mode is not capped. The extra
				  shard is what guarantees a value is retained
				  for at least `ttl_secs`; without it a value inserted just before a
				  rotation would expire a full slice early. Eviction therefore lands
				  in `[ttl_secs, ttl_secs + ttl_secs / effective ttl_generations)` —
				  never early.
				  Reduce `cache_size_per_key` if you want to keep total memory flat.
				  Explicitly setting `ttl_generations: 1` uses one shard and produces a
				  tumbling window (everything resets at once every `ttl_secs`) with the
				  same memory cost as no TTL. A clamp that reduces generations to 1
				  because `ttl_secs` is too short still keeps the extra write shard.
				  The `value_limit` cap is enforced against the summed shard counts,
				  which approximate the union cardinality across shards. Under
				  refresh-on-sighting, hot continuously-seen values may be counted in
				  more than one shard, so the effective cap can be as low as
				  `value_limit / (effective ttl_generations + 1)` for refresh-heavy
				  workloads. If this shows up as elevated
				  `tag_value_limit_exceeded_total` without a matching rise in distinct
				  admitted values, set `ttl_generations: 1`.

				**Reading `tag_cardinality_ttl_expirations_total`**: the counter reports
				cache slots reclaimed, the same unit `value_limit` is enforced against.
				In `exact` mode a slot is one distinct value, so the count is exact. In
				`probabilistic` mode it is an approximation of the distinct values that
				aged out of the retired shard, not a bound. Refresh-on-sighting can
				over-count: a hot value copied into a newer shard is still included
				when the old shard rotates out. A bloom false positive can under-count:
				`BloomFilterStorage::insert` leaves the shard count unchanged when the
				filter already reports the value as present, so a distinct accepted
				value can age out without being added to this counter. Treat it as an
				eviction-pressure signal, not as how many distinct values left the
				window.

				**`ttl_secs` shorter than `ttl_generations`**: the effective number of
				generations is silently capped to `ttl_secs` so the configured TTL
				window is honored exactly. For example `ttl_secs: 2, ttl_generations: 8`
				resolves to 2 generations of 1-second slices (not 8 generations of
				1-second slices, which would stretch the window to 8 s). When the
				clamp reduces generations to 1 (e.g. `ttl_secs: 1` with the default of
				4), probabilistic mode still keeps the extra write shard so retention
				stays in `[ttl_secs, 2·ttl_secs)` — only an explicit
				`ttl_generations: 1` selects the one-shard tumbling window.
				`ttl_generations: 0` is rejected at startup whenever `ttl_secs` is set.

				**Per-metric overrides do not inherit**: setting `ttl_secs` inside a
				`per_metric_limits.<name>` block (or leaving it unset there) fully
				replaces the global TTL for that metric — it does not fall back to
				the top-level `ttl_secs`. This mirrors the precedence rules for
				`value_limit`. To share the global TTL on a specific metric, copy the
				value explicitly.

				**Restarts still reset the cache** — see [restarts](#restarts).
				"""
		}

		per_tag_limits: {
			title: "Per-tag overrides"
			body: """
				`per_tag_limits` lets you override the cardinality settings for individual
				tag keys instead of changing the metric-level `value_limit`. It is supported
				at two scopes — the top level (applies to every metric that does not match a
				`per_metric_limits` entry) and inside a `per_metric_limits.<name>` block
				(applies only to that metric).

				Each entry uses one of two `mode` values:

				- `mode: limit_override` — track the tag with its own `value_limit`,
				  independent of the surrounding metric's `value_limit`.
				- `mode: excluded` — bypass cardinality tracking for this tag entirely.
				  Values pass through unchanged on every event, are not counted against any
				  `value_limit`, and are never added to the cache.

				```yaml
				type: tag_cardinality_limit
				value_limit: 500
				mode: exact

				# Applies to every metric that does NOT match a per_metric_limits entry below.
				per_tag_limits:
				  kube_pod_name:
				    # High cardinality is intentional for this tag — never track it.
				    mode: excluded
				  request_id:
				    # Tighten the cap for this tag without lowering the metric-level limit.
				    mode: limit_override
				    value_limit: 50

				per_metric_limits:
				  http_requests_total:
				    value_limit: 1000
				    mode: exact
				    # This metric has its own per-tag rules. The top-level per_tag_limits
				    # above is IGNORED for http_requests_total — `kube_pod_name` on this
				    # metric is therefore tracked against value_limit=1000.
				    per_tag_limits:
				      trace_id:
				        mode: excluded
				```

				Precedence is "nearest wins":

				1. If the metric matches a `per_metric_limits` entry, only that entry's
				   `per_tag_limits` is consulted; the top-level `per_tag_limits` is ignored
				   for that metric. (This mirrors how a per-metric `value_limit` shadows the
				   global `value_limit`.)
				2. Otherwise, the top-level `per_tag_limits` is consulted.
				3. Tags not listed in the applicable `per_tag_limits` fall back to the
				   surrounding metric's `value_limit` (per-metric, or global).
				"""
		}
	}

	telemetry: metrics: {
		tag_cardinality_ttl_expirations_total: components.sources.internal_metrics.output.metrics.tag_cardinality_ttl_expirations_total
		tag_value_limit_exceeded_total:        components.sources.internal_metrics.output.metrics.tag_value_limit_exceeded_total
		value_limit_reached_total:             components.sources.internal_metrics.output.metrics.value_limit_reached_total
	}
}
