The `remap` transform now logs runtime errors and counts them in `component_errors_total` unless the event goes to the `dropped` output:

| `drop_on_error` / `reroute_dropped` | Routing and error reporting |
| --- | --- |
| `false` / `false` | Default output. Errors are still logged and counted. |
| `false` / `true` | Default output. Errors are now logged and counted. |
| `true` / `false` | Discarded. Errors are still logged and counted. |
| `true` / `true` | `dropped` output. Errors are still not logged or counted. |

authors: JinchengCao
