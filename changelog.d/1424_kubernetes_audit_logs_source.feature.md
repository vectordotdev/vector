Added the `kubernetes_audit_logs` source to collect Kubernetes API server (`kube-apiserver`) JSONlines audit logs. It defaults to reading `/var/log/kubernetes/audit/*.log` with `3 MiB` (`3_145_728` bytes) line support, extracts timestamps from `stageTimestamp` (falling back to `requestReceivedTimestamp`), resolves node host identity via `self_node_name` (`VECTOR_SELF_NODE_NAME` or local hostname fallback), and rejects invalid or non-object JSON lines while preserving checkpoint progress.

authors: r3m8
