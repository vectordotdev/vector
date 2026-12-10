The `remap` transform now logs runtime errors and counts them in `component_errors_total` unless the event goes to the `dropped` output:

| `drop_on_error` | `reroute_dropped` | The event | Before | After |
| --- | --- | --- | --- | --- |
| `false` | `false` | goes to the default output | logged and counted | unchanged |
| `false` | `true` | goes to the default output | not logged or counted | logged and counted |
| `true` | `false` | is discarded | logged and counted | unchanged |
| `true` | `true` | goes to `dropped` | not logged or counted | unchanged |

authors: JinchengCao
