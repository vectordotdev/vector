package metadata

components: sources: kubernetes_events: {
	title: "Kubernetes Events"

	description: """
		Streams [`Event`](https://kubernetes.io/docs/reference/generated/kubernetes-api/v1.29/#event-v1-events-k8s-io)
		objects from the Kubernetes API so you can monitor changes happening inside your cluster.
		"""

	classes: {
		delivery:         "best_effort"
		deployment_roles: ["aggregator"]
		development:      "beta"
		egress_method:    "stream"
		stateful:         true
	}

	features: {
		auto_generated:   true
		acknowledgements: false
		collect: {
			checkpoint: enabled: false
			from: {
				service: services.kubernetes
				interface: socket: {
					api: {
						title: "Kubernetes API"
						url:   urls.kubernetes_api
					}
					direction: "outgoing"
					protocols: ["http"]
					ssl:       "optional"
				}
			}
		}
		multiline: enabled: false
	}

	support: {
		requirements: [
			"""
				[Kubernetes](\(urls.kubernetes)) version `\(services.kubernetes.versions)` is required.
				""",
			"""
				The service account running Vector must be allowed to `list` and `watch` `events` in the
				`events.k8s.io` API group (via a `ClusterRole` when `namespaces` is empty, or a `Role` in
				each configured namespace). Before Kubernetes 1.35, the built-in `view` `ClusterRole` only
				grants access to core-group `events` (`apiGroups: [""]`), not `events.k8s.io`. From
				Kubernetes 1.35 onward it covers `events.k8s.io` as well.
				""",
			"""
				When `leader_election.enabled` is `true`, the service account must also be allowed to `get`,
				`create`, and `update` `coordination.k8s.io/v1` Lease objects in the configured lease namespace.
				""",
		]
		warnings: []
	}

	installation: {
		platform_name: "kubernetes"
	}

	configuration: generated.components.sources.kubernetes_events.configuration

	how_it_works: {
		kubernetes_permissions: {
			title: "Kubernetes permissions"
			body: """
				Vector reads from the `events.k8s.io/v1` API, which is separate from core-group `events`
				(`apiGroups: [""]`).

				The Vector Helm chart only renders built-in RBAC for the `Agent` role. When deploying this
				source in an aggregator deployment (such as `role: Stateless-Aggregator`), create RBAC
				objects that grant permissions to the aggregator's `ServiceAccount` (in the examples below,
				`vector` in namespace `observability`).

				When `namespaces` is empty, bind a `ClusterRole` granting `list` and `watch` on `events` in
				`events.k8s.io`:

				```yaml
				apiVersion: rbac.authorization.k8s.io/v1
				kind: ClusterRole
				metadata:
				  name: vector-kubernetes-events
				rules:
				  - apiGroups: ["events.k8s.io"]
				    resources: ["events"]
				    verbs: ["list", "watch"]
				---
				apiVersion: rbac.authorization.k8s.io/v1
				kind: ClusterRoleBinding
				metadata:
				  name: vector-kubernetes-events
				subjects:
				  - kind: ServiceAccount
				    name: vector
				    namespace: observability
				roleRef:
				  apiGroup: rbac.authorization.k8s.io
				  kind: ClusterRole
				  name: vector-kubernetes-events
				```

				When `namespaces` is set (for example `namespaces: [kube-system]`), create a `Role` and
				`RoleBinding` in each watched namespace instead of a `ClusterRole`:

				```yaml
				apiVersion: rbac.authorization.k8s.io/v1
				kind: Role
				metadata:
				  name: vector-kubernetes-events
				  namespace: kube-system
				rules:
				  - apiGroups: ["events.k8s.io"]
				    resources: ["events"]
				    verbs: ["list", "watch"]
				---
				apiVersion: rbac.authorization.k8s.io/v1
				kind: RoleBinding
				metadata:
				  name: vector-kubernetes-events
				  namespace: kube-system
				subjects:
				  - kind: ServiceAccount
				    name: vector
				    namespace: observability
				roleRef:
				  apiGroup: rbac.authorization.k8s.io
				  kind: Role
				  name: vector-kubernetes-events
				```

				When `leader_election.enabled` is `true`, grant access to the Lease with a separate `Role`
				and `RoleBinding` in the lease namespace (`leader_election.lease.namespace`, which defaults
				to the namespace Vector runs in, for example `observability`). This namespace does not have
				to be one of the watched namespaces. Do not grant Lease access in a `ClusterRole`: that lets
				Vector modify every Lease in the cluster, including the control-plane leader election Leases
				in `kube-system` and the node heartbeat Leases in `kube-node-lease`.

				```yaml
				apiVersion: rbac.authorization.k8s.io/v1
				kind: Role
				metadata:
				  name: vector-kubernetes-events-lease
				  namespace: observability # The lease namespace.
				rules:
				  # Kubernetes cannot restrict `create` by object name.
				  - apiGroups: ["coordination.k8s.io"]
				    resources: ["leases"]
				    verbs: ["create"]
				  - apiGroups: ["coordination.k8s.io"]
				    resources: ["leases"]
				    resourceNames: ["vector-kubernetes-events"] # The value of `leader_election.lease.name`.
				    verbs: ["get", "update"]
				---
				apiVersion: rbac.authorization.k8s.io/v1
				kind: RoleBinding
				metadata:
				  name: vector-kubernetes-events-lease
				  namespace: observability
				subjects:
				  - kind: ServiceAccount
				    name: vector
				    namespace: observability
				roleRef:
				  apiGroup: rbac.authorization.k8s.io
				  kind: Role
				  name: vector-kubernetes-events-lease
				```
				"""
		}
		leader_election: {
			title: "Leader election and failover"
			body: """
				With `leader_election.enabled` set to `true`, replicas coordinate through a
				`coordination.k8s.io/v1` Lease so that only one replica streams events at a time.

				The active leader saves its watch progress — the last handled Kubernetes `resourceVersion`
				for each watch stream — as an annotation on the Lease, updated with each renewal. When
				leadership changes hands, the new leader resumes each watch from that saved checkpoint
				instead of replaying all retained Event objects.

				The checkpoints are only valid for the configuration that produced them. When `namespaces`,
				`selectors`, `include`, or `max_event_age_seconds` change, the new leader discards the stored
				checkpoints, lists the retained events again, and re-emits every event younger than
				`max_event_age_seconds`. During a rolling configuration update, replicas with the old and new
				configuration can discard each other's checkpoints while they take turns as leader.

				On a graceful shutdown the leader writes its final checkpoints and releases the Lease, so
				another replica takes over immediately instead of waiting for the lease to expire.

				Delivery across failover is best-effort. Even while a saved `resourceVersion` remains in
				API-server watch history, an Event can be skipped if takeover takes longer than
				`max_event_age_seconds`, or a buffered log can be lost if a leader persists its checkpoint
				and terminates before downstream sinks finish delivering it. If the API server expires a
				stored `resourceVersion` (`410 Gone`), Vector falls back to a fresh list, which can miss
				deleted events or intermediate updates.

				Duplicates also remain possible during failover (for example, when a partitioned leader
				keeps sending until its renew deadline expires) or after a fresh list. Downstream consumers
				can suppress duplicates using the combination of the event's UID and `resourceVersion`:

				```vrl
				# Legacy log namespace (default)
				uid = .event_uid
				version = .event.metadata.resourceVersion

				# With log namespacing enabled (schema.log_namespace: true)
				uid = %kubernetes_events.event_uid
				version = .metadata.resourceVersion
				```
				"""
		}
	}

	output: logs: {
		legacy: {
			description: """
				Legacy log namespace layout (default when `schema.log_namespace` is `false`). Represents a
				Kubernetes [`Event`](https://kubernetes.io/docs/reference/generated/kubernetes-api/v1.29/#event-v1-events-k8s-io)
				object wrapped under `.event`, with derived fields at the top level (for example,
				`condition: '.verb == "UPDATED"'`).
				"""
			fields: {
				event: {
					description: """
						The full Kubernetes event payload. `metadata.managedFields` is removed unless
						`managed_fields` is set to `include`.
						"""
					required: true
					type: object: options: {}
				}
				event_uid: {
					description: "Unique identifier of the Kubernetes event."
					required:    true
					type: string: {
						examples: ["6b6890ca-47f8-4b04-ae15-986bfdcae4d5"]
					}
				}
				old_event: {
					description: """
						The previous version of the Kubernetes event payload. Only present on updates when
						`deduplication.previous_event` is set to `include` and the previous version is still in the
						deduplication cache.
						"""
					required: false
					type: object: options: {}
				}
				message: {
					description: "Human-readable description of what happened (empty string if the Kubernetes event has no note)."
					required:    true
					type: string: {
						examples: ["Created pod: web-7c5ddbdf54-x2v9k"]
					}
				}
				namespace: {
					description: "Namespace where the event occurred."
					required:    false
					type: string: {
						examples: ["kube-system"]
					}
				}
				reason: {
					description: "Why the action was taken."
					required:    false
					type: string: {
						examples: ["SuccessfulCreate"]
					}
				}
				reporting_controller: {
					description: "Name of the controller that emitted the event."
					required:    false
					type: string: {
						examples: ["replicaset-controller"]
					}
				}
				reporting_instance: {
					description: "Identifier of the controller instance that emitted the event."
					required:    false
					type: string: {
						examples: ["kubelet-ip-10-0-0-1"]
					}
				}
				source_type: {
					description: "The name of the source type."
					required:    true
					type: string: {
						examples: ["kubernetes_events"]
					}
				}
				timestamp: fields._current_timestamp & {
					description: """
						The time the Kubernetes event occurred, taken from `series.lastObservedTime`, `eventTime`,
						`deprecatedLastTimestamp`, `deprecatedFirstTimestamp`, or `metadata.creationTimestamp`, in
						that order. Falls back to the time Vector received the event.
						"""
				}
				type: {
					description: "Event type (for example `Normal` or `Warning`)."
					required:    false
					type: string: {
						examples: ["Normal"]
					}
				}
				verb: {
					description: "Derived Vector verb for the event (`ADDED` or `UPDATED`)."
					required:    true
					type: string: {
						examples: ["ADDED", "UPDATED"]
					}
				}
			}
		}
		namespaced: {
			description: """
				Vector log namespace layout (when `schema.log_namespace` is `true`). The Kubernetes
				[`Event`](https://kubernetes.io/docs/reference/generated/kubernetes-api/v1.29/#event-v1-events-k8s-io)
				payload is placed directly at the event root (`.`, for example `.metadata.resourceVersion`),
				and derived source fields live in event metadata under `%kubernetes_events` (for example,
				`condition: '%kubernetes_events.verb == "UPDATED"'`).
				"""
			fields: {
				".": {
					description: """
						The full Kubernetes event payload at the log root (for example `.metadata.resourceVersion`,
						`.note`, `.reason`, and `.regarding`). `metadata.managedFields` is removed unless
						`managed_fields` is set to `include`.
						"""
					required: true
					type: object: options: {}
				}
				"%kubernetes_events.event_uid": {
					description: "Unique identifier of the Kubernetes event."
					required:    true
					type: string: {
						examples: ["6b6890ca-47f8-4b04-ae15-986bfdcae4d5"]
					}
				}
				"%kubernetes_events.message": {
					description: "Human-readable description of what happened (empty string if the Kubernetes event has no note). Registered with the `message` semantic meaning."
					required:    true
					type: string: {
						examples: ["Created pod: web-7c5ddbdf54-x2v9k"]
					}
				}
				"%kubernetes_events.namespace": {
					description: "Namespace where the event occurred."
					required:    false
					type: string: {
						examples: ["kube-system"]
					}
				}
				"%kubernetes_events.old_event": {
					description: """
						The previous version of the Kubernetes event payload. Only present on updates when
						`deduplication.previous_event` is set to `include` and the previous version is still in the
						deduplication cache.
						"""
					required: false
					type: object: options: {}
				}
				"%kubernetes_events.reason": {
					description: "Why the action was taken."
					required:    false
					type: string: {
						examples: ["SuccessfulCreate"]
					}
				}
				"%kubernetes_events.reporting_controller": {
					description: "Name of the controller that emitted the event."
					required:    false
					type: string: {
						examples: ["replicaset-controller"]
					}
				}
				"%kubernetes_events.reporting_instance": {
					description: "Identifier of the controller instance that emitted the event."
					required:    false
					type: string: {
						examples: ["kubelet-ip-10-0-0-1"]
					}
				}
				"%kubernetes_events.timestamp": fields._current_timestamp & {
					description: """
						The time the Kubernetes event occurred, taken from `series.lastObservedTime`, `eventTime`,
						`deprecatedLastTimestamp`, `deprecatedFirstTimestamp`, or `metadata.creationTimestamp`, in
						that order. Falls back to the time Vector received the event. Registered with the
						`timestamp` semantic meaning.
						"""
				}
				"%kubernetes_events.type": {
					description: "Event type (for example `Normal` or `Warning`)."
					required:    false
					type: string: {
						examples: ["Normal"]
					}
				}
				"%kubernetes_events.verb": {
					description: "Derived Vector verb for the event (`ADDED` or `UPDATED`)."
					required:    true
					type: string: {
						examples: ["ADDED", "UPDATED"]
					}
				}
				"%vector.ingest_timestamp": fields._current_timestamp & {
					description: "The time Vector received the event."
				}
				"%vector.source_type": {
					description: "The name of the source type."
					required:    true
					type: string: {
						examples: ["kubernetes_events"]
					}
				}
			}
		}
	}
}
