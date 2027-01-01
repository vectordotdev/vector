The `kubernetes_logs` source now increments `component_discarded_events_total` when it drops a log line that does not match the CRI log format. Before this fix, the source only incremented `component_errors_total` for these lines.

authors: nphilemon
