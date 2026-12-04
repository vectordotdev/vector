The `datadog_metrics` sink no longer sends counters with an interval under one second as rates
with infinite or `NaN` values. Such intervals are now sent as one second, and the value is scaled
by the same interval, so the count is kept. Intervals of one second or more are not changed.

authors: gremlinops
