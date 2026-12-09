The `remap` transform now logs and counts runtime errors in `component_errors_total` when `reroute_dropped` is `true` and
`drop_on_error` is `false`. Before, these errors were neither logged nor counted, even though the event went to the
default output instead of `dropped`. Events that are rerouted to `dropped` are still not logged or counted.

authors: JinchengCao
