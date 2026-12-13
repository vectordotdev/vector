The `remap` transform no longer panics when a VRL program makes a metric edit that the metric rejects, such as assigning a string to `.gauge.value`, and a later expression then fails because it expects the assigned type. The event is now handled like any other runtime error: by default the original event is forwarded, and `drop_on_error` and `reroute_dropped` apply as usual.

authors: JinchengCao
