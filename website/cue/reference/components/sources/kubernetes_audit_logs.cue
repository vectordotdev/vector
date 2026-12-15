package metadata

components: sources: kubernetes_audit_logs: {
	_directory: "/var/log/kubernetes/audit"

	title: "Kubernetes Audit Logs"

	description: "Collect audit logs from Kubernetes API servers."

	classes: {
		delivery:         "at_least_once"
		deployment_roles: ["daemon"]
		development:      "beta"
		egress_method:    "stream"
		stateful:         false
	}

	features: {
		auto_generated:   true
		acknowledgements: true
		collect: {
			checkpoint: enabled: true
			from: {
				service: services.kubernetes

				interface: file_system: {
					directory: _directory
				}
			}
		}
		multiline: enabled: false
	}

	support: {
		requirements: [
			"""
				`kube-apiserver` must be configured with `--audit-policy-file`, `--audit-log-path`,
				and `--audit-log-format=json` (default).
				""",
			"""
				Vector must run on control-plane nodes where `kube-apiserver` writes audit log files,
				with read access to `\(_directory)` and execute permissions on its parent directories.
				No Kubernetes API RBAC permissions are required.
				""",
			"""
				This source only supports the audit log backend on self-managed control planes using
				vanilla `kubeadm` defaults (`\(_directory)/*.log`). Managed clusters (EKS, GKE, AKS)
				never expose control-plane audit log files or let you set `--audit-webhook-config-file`,
				and other distributions such as k3s and RKE2 write to
				`/var/lib/rancher/{k3s,rke2}/server/logs/audit.log` (requiring a custom `include`). For
				self-managed clusters using `--audit-webhook-config-file`, use
				[`http_server`](/docs/reference/configuration/sources/http_server/) with the JSON codec.
				""",
		]
		warnings: [
			"""
				This source is only tested on Linux.
				""",
			"""
				At the `Request` and `RequestResponse` audit levels, audit records include full
				Kubernetes API object bodies, including `Secret` objects. Restrict sensitive
				resources in your audit policy (for example to `Metadata` or `None`) or redact
				sensitive fields downstream using the [`remap`](\(urls.vector_remap_transform))
				transform.
				""",
		]
	}

	installation: {
		platform_name: null
	}

	configuration: generated.components.sources.kubernetes_audit_logs.configuration

	output: logs: line: {
		description: "A structured Kubernetes `audit.k8s.io/v1` `Event` record."
		fields: {
			"*": {
				description: "Each field from the parsed `audit.k8s.io/v1` JSON object is emitted at the event root."
				required:    true
				type: "*": {}
			}
			file: {
				description: "The absolute path of originating audit log file."
				required:    true
				type: string: {
					examples: ["\(_directory)/audit.log"]
				}
			}
			host: fields._local_host
			source_type: {
				description: "The name of the source type."
				required:    true
				type: string: {
					examples: ["kubernetes_audit_logs"]
				}
			}
			timestamp: fields._current_timestamp & {
				description: "Parsed from `stageTimestamp`, falling back to `requestReceivedTimestamp` (or the ingestion time if neither is present in the Legacy namespace). In the Vector namespace, `%kubernetes_audit_logs.timestamp` is left undefined when neither is present."
			}
		}
	}

	examples: [
		{
			_file: "\(_directory)/audit.log"
			title: "Kubernetes API Server Audit Event"

			configuration: {}
			input: """
				{"kind":"Event","apiVersion":"audit.k8s.io/v1","level":"Metadata","auditID":"a8e7c9f0-1234-4567-89ab-cdef01234567","stage":"ResponseComplete","requestURI":"/api/v1/namespaces/default/pods","verb":"list","user":{"username":"system:apiserver","groups":["system:masters"]},"responseStatus":{"metadata":{},"code":200},"requestReceivedTimestamp":"2026-01-01T10:00:00Z","stageTimestamp":"2026-01-01T10:00:02.500Z"}
				"""
			output: log: {
				apiVersion:               "audit.k8s.io/v1"
				auditID:                  "a8e7c9f0-1234-4567-89ab-cdef01234567"
				file:                     _file
				host:                     _values.local_host
				kind:                     "Event"
				level:                    "Metadata"
				requestReceivedTimestamp: "2026-01-01T10:00:00Z"
				requestURI:               "/api/v1/namespaces/default/pods"
				responseStatus: {
					code:     200
					metadata: {}
				}
				source_type:    "kubernetes_audit_logs"
				stage:          "ResponseComplete"
				stageTimestamp: "2026-01-01T10:00:02.500Z"
				timestamp:      "2026-01-01T10:00:02.500Z"
				user: {
					groups:   ["system:masters"]
					username: "system:apiserver"
				}
				verb: "list"
			}
		},
	]

	how_it_works: {
		invalid_records: {
			title: "Invalid and non-object JSON lines"
			body: """
				Empty or whitespace-only lines are skipped silently. Lines containing invalid JSON syntax
				or non-object JSON values (such as arrays or scalars) emit a parser error, drop only the
				malformed line, and advance the file checkpoint so tailing continues uninterrupted.
				"""
		}

		kube_apiserver_configuration: {
			title: "Configuring kube-apiserver audit logging"
			body: """
				Vector tails the JSONlines audit files written by the [Kubernetes API server](\(urls.kubernetes_api_server))
				when configured with `--audit-policy-file`, `--audit-log-path=\(_directory)/audit.log`, and
				`--audit-log-format=json`. Rotated log files (for example `audit-<timestamp>.log`) are
				matched by the default `include` pattern `\(_directory)/*.log` and drained oldest-first
				to reclaim disk space promptly.

				Because `Request` and `RequestResponse` audit events embed full Kubernetes API objects,
				`max_line_bytes` defaults to 3 MiB (`3145728` bytes) and `max_read_bytes` defaults to
				256 KiB (`262144` bytes). Large `RequestResponse` list responses can still exceed
				3 MiB, and lines over `max_line_bytes` are discarded (dropping those audit records);
				increase `max_line_bytes` or enable `kube-apiserver` truncation with
				`--audit-log-truncate-enabled` and `--audit-log-truncate-max-event-size`. See
				[Kubernetes Auditing](https://kubernetes.io/docs/tasks/debug/debug-cluster/audit/)
				for flag and rotation details.
				"""
		}

		kubernetes_deployment_prerequisites: {
			title: "Kubernetes deployment prerequisites"
			body: """
				When deploying Vector as a [DaemonSet](\(urls.kubernetes_daemonset)) to collect API server audit logs:

				* **Control-plane tolerations**: `kube-apiserver` runs on control-plane nodes, so Vector Pods
				  require matching tolerations (such as `node-role.kubernetes.io/control-plane:NoSchedule`).
				  Worker nodes where no matching files exist poll cleanly without failing.
				* **Audit directory volume visibility**: Ensure `\(_directory)` is visible read-only inside
				  the Vector container via a [`hostPath`](\(urls.kubernetes_host_path)) mount (for example mounting
				  `/var/log` or `\(_directory)` directly). Update `include` and add the corresponding volume
				  mount if `--audit-log-path` points outside `/var/log`.
				* **Non-root `securityContext` read permissions**: `kube-apiserver` commonly creates audit log
				  files with `0600` or `0640` permissions owned by `root`. If Vector runs as a non-root user,
				  grant read permissions using a shared group/`fsGroup`, [POSIX ACLs](\(urls.posix_acls)), or
				  the [`CAP_DAC_READ_SEARCH`](\(urls.linux_capability)) Linux capability.
				* **`VECTOR_SELF_NODE_NAME` and `data_dir` persistence**: Inject `VECTOR_SELF_NODE_NAME` from
				  `spec.nodeName` using the Kubernetes Downward API so `host` records the Node name rather
				  than the Pod name (falling back to the local hostname if unset). Persist `data_dir` on a
				  node-local volume (such as `/var/lib/vector`) so file checkpoints survive Pod restarts.
				"""
		}

		scope: {
			title: "Supported environments and audit backends"
			body: """
				This source only covers the `kube-apiserver` audit log backend on self-managed
				control planes using vanilla `kubeadm` defaults (`\(_directory)/*.log`):

				* **Managed clusters**: EKS, GKE, and AKS never expose control-plane audit log
				  files on nodes or let you set `--audit-webhook-config-file`.
				* **Other distributions**: k3s and RKE2 write audit logs to
				  `/var/lib/rancher/{k3s,rke2}/server/logs/audit.log`, which the default `include`
				  pattern does not match; override `include` (and the host volume mount) to collect
				  them.
				* **Webhook backend**: For `--audit-webhook-config-file` on self-managed clusters, use
				  the [`http_server`](/docs/reference/configuration/sources/http_server/) source with
				  the JSON codec.
				"""
		}

		timestamp_extraction: {
			title: "Timestamp extraction"
			body: """
				Each event timestamp is extracted from `stageTimestamp`, falling back to
				`requestReceivedTimestamp` (RFC3339). In the Legacy namespace, it falls back to
				the ingestion time if neither field is present; in the Vector namespace,
				`%kubernetes_audit_logs.timestamp` is left undefined when neither is present. Both
				original fields remain intact in the event payload.
				"""
		}
	}

	telemetry: metrics: {
		checkpoints_total:                        components.sources.internal_metrics.output.metrics.checkpoints_total
		checksum_errors_total:                    components.sources.internal_metrics.output.metrics.checksum_errors_total
		files_added_total:                        components.sources.internal_metrics.output.metrics.files_added_total
		files_deleted_total:                      components.sources.internal_metrics.output.metrics.files_deleted_total
		files_resumed_total:                      components.sources.internal_metrics.output.metrics.files_resumed_total
		files_unwatched_bytes_unread_total:       components.sources.internal_metrics.output.metrics.files_unwatched_bytes_unread_total
		files_unwatched_total:                    components.sources.internal_metrics.output.metrics.files_unwatched_total
		files_unwatched_with_unknown_bytes_total: components.sources.internal_metrics.output.metrics.files_unwatched_with_unknown_bytes_total
		open_files:                               components.sources.internal_metrics.output.metrics.open_files
	}
}
