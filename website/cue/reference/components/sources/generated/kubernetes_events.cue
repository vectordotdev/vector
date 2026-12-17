package metadata

generated: components: sources: kubernetes_events: configuration: {
	deduplication: {
		description: "Deduplication settings."
		required:    false
		type: object: options: {
			max_entries: {
				description: """
					Maximum number of events tracked in the deduplication cache.

					When the cache is full, the least recently seen event is evicted. An evicted event can be
					emitted again if the watch restarts and lists it, and an update to it is emitted without
					`old_event`.
					"""
				required: false
				type: uint: {
					default: 100000
					unit:    "events"
				}
			}
			previous_event: {
				description: """
					Controls whether the previous version of the event is included in the emitted payload on updates.

					When set to `include`, a full copy of each tracked event is kept in the deduplication cache
					and attached as `old_event` when available, which increases memory usage.
					"""
				required: false
				type: string: {
					default: "omit"
					enum: {
						include: "Cache full event payloads in the deduplication cache and attach `old_event` on updates when available."
						omit:    "Do not cache full event payloads or attach `old_event` on updates."
					}
				}
			}
			retention_seconds: {
				description: """
					Retention window for deduplication state.

					Must be greater than zero. This should be at least as large as `max_event_age_seconds`;
					otherwise a watch restart can re-emit events that are older than the retention window but
					still within the maximum age.
					"""
				required: false
				type: uint: {
					default: 3600
					unit:    "seconds"
				}
			}
		}
	}
	include: {
		description: """
			Client-side filters applied to received events.

			An event is forwarded only if it matches every non-empty list.
			"""
		required: false
		type: object: options: {
			involved_object_kinds: {
				description: "Restricts the source to the specified involved object kinds. Empty means all kinds."
				required:    false
				type: array: {
					default: []
					items: type: string: examples: ["Pod"]
				}
			}
			reasons: {
				description: "Restricts the source to the specified reasons. Empty means all reasons."
				required:    false
				type: array: {
					default: []
					items: type: string: examples: ["FailedScheduling"]
				}
			}
			types: {
				description: "Restricts the source to the specified event types (for example, `Warning`). Empty means all types."
				required:    false
				type: array: {
					default: []
					items: type: string: examples: ["Warning"]
				}
			}
		}
	}
	kube_config_file: {
		description: "Path to a kubeconfig file. If omitted, in-cluster configuration or the local kubeconfig is used."
		required:    false
		type: string: examples: ["/path/to/kubeconfig"]
	}
	leader_election: {
		description: """
			Lease-based leader election settings for running multiple replicas safely.

			The elected leader saves the last handled Kubernetes `resourceVersion` for each watch stream
			as an annotation on the Lease object so that another replica taking over can resume watch
			progress from that checkpoint. Failover is best-effort: events can age out under
			`max_event_age_seconds`, buffered logs may be lost if a leader stops before delivery, and
			duplicates can occur during failover or after watch history expires. Downstream consumers
			can suppress duplicates using the event's `event_uid` and `resourceVersion`. If the
			checkpoint data would exceed Kubernetes' total annotation size limit, Vector keeps renewing
			the Lease without a checkpoint and the next leader starts with a fresh list.
			"""
		required: false
		type: object: options: {
			enabled: {
				description: "Enables Lease-based leader election."
				required:    false
				type: bool: default: false
			}
			identity: {
				description: """
					Identity of this replica for leader election.

					When leader election is enabled and this option is omitted or empty, Vector reads the
					`VECTOR_SELF_POD_NAME` environment variable and falls back to `HOSTNAME` when it is unset
					or empty.

					The resolved value must be unique per replica; if two replicas share an identity, both
					treat the Lease as self-held and stream events simultaneously. Set an explicit value when
					multiple Vector processes run on the same host.
					"""
				required: false
				type: string: examples: ["vector-0"]
			}
			lease: {
				description: "Kubernetes Lease object settings."
				required:    false
				type: object: options: {
					duration_seconds: {
						description: """
							Lease duration.

							Must be greater than `renew_deadline_seconds`.
							"""
						required: false
						type: uint: {
							default: 15
							unit:    "seconds"
						}
					}
					name: {
						description: """
							Name of the Kubernetes Lease object used for coordination.

							This is required when leader election is enabled. All replicas of the same logical source
							must use the same name, and separate sources in the same Lease namespace must use different
							names.
							"""
						required: false
						type: string: examples: ["vector-kubernetes-events"]
					}
					namespace: {
						description: """
							Namespace containing the Kubernetes Lease object.

							If omitted, Vector uses `VECTOR_SELF_POD_NAMESPACE`, then the in-cluster service account
							namespace file, then `default`.
							"""
						required: false
						type: string: examples: ["observability"]
					}
				}
			}
			renew_deadline_seconds: {
				description: """
					Maximum time this replica will continue as leader without a successful renewal.

					Must be greater than `retry_period_seconds` and less than `lease.duration_seconds`.
					"""
				required: false
				type: uint: {
					default: 10
					unit:    "seconds"
				}
			}
			retry_period_seconds: {
				description: """
					Time between leader election acquire and renew attempts.

					Must be greater than zero and less than `renew_deadline_seconds`.
					"""
				required: false
				type: uint: {
					default: 2
					unit:    "seconds"
				}
			}
		}
	}
	managed_fields: {
		description: """
			Controls whether `metadata.managedFields` is kept in emitted events.

			Kubernetes uses this field to record which client manages which fields of the Event for
			server-side apply. It is rarely useful for analyzing events and makes each payload larger,
			so it is omitted by default, including from `old_event` and the deduplication cache.
			"""
		required: false
		type: string: {
			default: "omit"
			enum: {
				include: "Preserve `metadata.managedFields` in emitted events, `old_event`, and the deduplication cache."
				omit:    "Remove `metadata.managedFields` from emitted events, `old_event`, and the deduplication cache."
			}
		}
	}
	max_event_age_seconds: {
		description: """
			Maximum age of an event to forward.

			Set to `0` to disable the age filter. Without leader election, every start or reload lists
			the retained events again and re-emits every event younger than this age, because there is
			no checkpoint and the deduplication cache starts empty. With leader election, the same happens
			when `namespaces`, `selectors`, `include`, or this option change, because the stored
			checkpoints are discarded.
			"""
		required: false
		type: uint: {
			default: 3600
			unit:    "seconds"
		}
	}
	namespaces: {
		description: "Limits the collection to the specified namespaces. If empty, all namespaces are watched."
		required:    false
		type: array: {
			default: []
			items: type: string: examples: ["kube-system"]
		}
	}
	selectors: {
		description: "Kubernetes selectors applied to the events list and watch requests."
		required:    false
		type: object: options: {
			field: {
				description: """
					[Field selector][field_selector] applied to the events list and watch requests.

					[field_selector]: https://kubernetes.io/docs/concepts/overview/working-with-objects/field-selectors/
					"""
				required: false
				type: string: examples: ["regarding.kind=Pod"]
			}
			label: {
				description: """
					[Label selector][label_selector] applied to the events list and watch requests.

					This matches the labels of the Event objects themselves, not the labels of the objects they
					refer to. Most Kubernetes components emit Events without labels.

					[label_selector]: https://kubernetes.io/docs/concepts/overview/working-with-objects/labels/#label-selectors
					"""
				required: false
				type: string: examples: ["app.kubernetes.io/managed-by=helm"]
			}
		}
	}
	watch_timeout_seconds: {
		description: """
			Timeout applied to the Kubernetes watch call.

			Must be between 1 and 294 seconds.
			"""
		required: false
		type: uint: {
			default: 290
			unit:    "seconds"
		}
	}
}
