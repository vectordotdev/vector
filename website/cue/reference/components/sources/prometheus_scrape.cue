package metadata

components: sources: prometheus_scrape: {
	title: "Prometheus Scrape"

	classes: {
		delivery:         "at_least_once"
		deployment_roles: ["daemon", "sidecar"]
		development:      "stable"
		egress_method:    "batch"
		stateful:         false
	}

	features: {
		auto_generated:   true
		acknowledgements: false
		collect: {
			checkpoint: enabled: false
			from: {
				service: services.prometheus_client

				interface: socket: {
					api: {
						title: "Prometheus"
						url:   urls.prometheus_text_based_exposition_format
					}
					direction: "outgoing"
					protocols: ["http"]
					ssl:       "optional"
				}
			}
			proxy: enabled: true
			tls: {
				enabled:                true
				can_verify_certificate: true
				can_verify_hostname:    true
				enabled_default:        false
				enabled_by_scheme:      true
			}
		}
		multiline: enabled: false
	}

	support: {
		requirements: []
		warnings:     []
	}

	installation: {
		platform_name: null
	}

	configuration: generated.components.sources.prometheus_scrape.configuration & {
		endpoints: warnings: ["You must explicitly add the path to URL endpoints. Vector will _not_ automatically add `/metrics`."]
	}

	how_it_works: {
		duplicate_tag_names: {
			title: "Duplicate tag names"
			body: """
				Multiple tags with the same name are invalid within Prometheus. Prometheus
				itself will reject a metric with duplicate tags. Vector will accept the metric,
				but will only take the last value for each tag name specified.
				"""
		}

		query_params_structure: {
			title: "Query params structure"
			body: """
				In query params, key needs to be `match[]` with array of values

				```yaml
				sources:
					source0:
						query:
							"match[]":
								- '{job="somejob"}'
								- '{__name__=~"job:.*"}'
				```
				"""
		}

		unix_sockets: {
			title: "Unix sockets"
			body: """
				On Unix-like systems, an `endpoints` entry can be a Unix socket instead of a URL.
				Vector scrapes the socket over plain HTTP, without TLS or a proxy.

				```yaml
				sources:
				  prometheus:
				    type: prometheus_scrape
				    endpoints:
				      - http://localhost:9090/metrics
				      - socket_path: /var/run/app.sock
				        metrics_path: /api/v1/metrics
				```
				"""
		}

		http_service_discovery: {
			title: "HTTP service discovery"
			body: """
				An `http` entry in `targets` polls a [Prometheus HTTP service discovery endpoint](https://prometheus.io/docs/prometheus/latest/http_sd/).
				Each entry specifies exactly one of `static`, `http`, or `kubernetes`. You can combine
				multiple HTTP endpoints, static URLs, and one Kubernetes Pod discovery group.

				```yaml
				sources:
				  infrastructure_metrics:
				    type: prometheus_scrape
				    scrape_interval_secs: 15
				    scrape_timeout_secs: 5
				    targets:
				      - static:
				          urls: [http://localhost:9100/metrics]
				      - http:
				          url: https://inventory.example.com/api/v1/scrape-targets
				          refresh_interval_secs: 60
				          timeout_secs: 5
				```

				Vector sends a GET request at startup and refreshes each endpoint independently.
				The `X-Prometheus-Refresh-Interval-Seconds` header reports the configured interval.
				Static scrapes start immediately. Each scrape tick uses the latest complete response.
				The service must return HTTP 200 with `Content-Type: application/json` (optionally with
				parameters such as `charset=utf-8`) and an array of target groups like this one.

				```json
				[
				  {
				    "targets": ["server01.example.com:9100", "[2001:db8::1]:9100"],
				    "labels": {"job": "node", "region": "us-east-1", "__scheme__": "https"}
				  }
				]
				```

				Each group requires a `targets` array of hosts with optional ports. Enclose IPv6
				addresses in brackets. The optional `labels` object maps names to string values.
				Vector uses HTTP and `/metrics` by default and supports these overrides.

				| Label | Effect |
				| --- | --- |
				| `__scheme__` | Sets `http` or `https`. |
				| `__metrics_path__` | Sets an absolute path without a query or fragment. |
				| `__param_<name>` | Adds a URL-encoded query parameter. Vector appends source `query` values, including repeated keys. |

				Vector ignores other `__` labels, including `__address__`. It does not run Prometheus
				relabeling rules. Ordinary labels become metric tags. An explicit discovery label
				takes precedence over a generated `instance_tag` or `endpoint_tag` of the same name.
				With `honor_labels: true`, the exporter's value wins. Otherwise Vector moves a
				conflicting exporter value to `exported_<name>` and applies the target label.
				For HTTP discovery, Vector repeats the `exported_` prefix until the name is free
				in both the metric and the target labels.

				Vector scrapes each distinct combination of final URL and ordinary labels once per
				tick across HTTP groups. Different jobs on the same URL get separate requests.
				Static and Kubernetes targets are scheduled separately.

				Vector requests uncompressed JSON by default and also accepts gzip. Both the received
				and decompressed response must fit within `VECTOR_MAX_DECOMPRESSED_SIZE_BYTES`.
				An empty array (`[]`) clears that endpoint's targets. Requests in progress can finish.
				If a refresh fails or any target is invalid, Vector keeps that endpoint's previous
				list and retries at the next refresh. Before the first success the list is empty.

				**Use only trusted discovery services.** They can direct requests to any reachable
				host, including over plaintext HTTP. Each discovered target receives the source's
				scrape credentials and headers. Configure discovery `auth` (basic, bearer, or custom),
				`headers`, and `tls` inside the `http` entry. These settings apply only to discovery.
				Discovery inherits the source proxy settings unless overridden with `http.proxy`.
				Keep secrets out of target URLs and labels, which may appear in telemetry.
				"""
		}

		kubernetes_pod_discovery: {
			title: "Kubernetes Pod discovery"
			body: """
				A `kubernetes` entry in `targets` discovers scrape targets from Kubernetes Pods. Vector
				watches Pods through the Kubernetes API and scrapes every Pod annotated with
				`prometheus.io/scrape: "true"`. These annotations control each target:

				| Annotation | Default | Description |
				| --- | --- | --- |
				| `prometheus.io/scrape` | | Must be `"true"` for the Pod to be scraped. |
				| `prometheus.io/port` | See below | The port number or the name of a TCP container port. |
				| `prometheus.io/path` | `default_path` | The path to scrape. |
				| `prometheus.io/scheme` | `default_scheme` | `http` or `https`. |
				| `prometheus.io/param_<name>` | | Adds `<name>` as a query parameter. |

				`annotation_prefix` changes the `prometheus.io` prefix, and `namespaces` and
				`label_selector` limit which Pods are watched.

				Without a port annotation, Vector scrapes the TCP container ports named `metrics`,
				`prometheus`, or `http-metrics`, or else the first TCP container port. Only regular
				containers (`spec.containers`) are considered, not init or ephemeral containers. Vector
				uses the Pod's primary IP address (`status.podIP`).

				Vector skips Pods that have no IP address yet and Pods in the `Pending`, `Succeeded`, or
				`Failed` phase. Pods in the `Unknown` phase are still scraped, and readiness isn't
				required.

				Metrics from discovered Pods get the `namespace`, `pod`, `node`, and `container` tags,
				plus the labels and annotations listed in `pod_label_tags` and `pod_annotation_tags`.
				When a scraped metric already has one of these labels, `honor_labels` decides which value
				is kept, as it does for `instance_tag`. For exporters such as kube-state-metrics, set
				`honor_labels: true` to preserve metric labels that conflict with discovery tags. Use a
				separate source if other targets require different conflict handling.

				Static URLs and discovered Pods can be scraped by the same source:

				```yaml
				sources:
				  prometheus:
				    type: prometheus_scrape
				    targets:
				      - static:
				          urls:
				            - http://localhost:9090/metrics
				      - kubernetes:
				          role: pod
				          namespaces: [monitoring]
				          label_selector: "app.kubernetes.io/part-of=my-app"
				```

				Only `role: pod` is supported, and a source can have one `kubernetes` entry.
				"""
		}

		kubernetes_permissions: {
			title: "Kubernetes permissions"
			body: """
				Vector's service account needs permission to `list` and `watch` Pods. Without
				`namespaces`, Vector watches every namespace, which needs a `ClusterRole`:

				```yaml
				apiVersion: rbac.authorization.k8s.io/v1
				kind: ClusterRole
				metadata:
				  name: vector-prometheus-pod-discovery
				rules:
				  - apiGroups: [""]
				    resources: ["pods"]
				    verbs: ["list", "watch"]
				---
				apiVersion: rbac.authorization.k8s.io/v1
				kind: ClusterRoleBinding
				metadata:
				  name: vector-prometheus-pod-discovery
				roleRef:
				  apiGroup: rbac.authorization.k8s.io
				  kind: ClusterRole
				  name: vector-prometheus-pod-discovery
				subjects:
				  - kind: ServiceAccount
				    name: vector
				    namespace: vector
				```

				With `namespaces`, a `Role` and `RoleBinding` in each listed namespace is enough:

				```yaml
				apiVersion: rbac.authorization.k8s.io/v1
				kind: Role
				metadata:
				  name: vector-prometheus-pod-discovery
				  namespace: monitoring
				rules:
				  - apiGroups: [""]
				    resources: ["pods"]
				    verbs: ["list", "watch"]
				---
				apiVersion: rbac.authorization.k8s.io/v1
				kind: RoleBinding
				metadata:
				  name: vector-prometheus-pod-discovery
				  namespace: monitoring
				roleRef:
				  apiGroup: rbac.authorization.k8s.io
				  kind: Role
				  name: vector-prometheus-pod-discovery
				subjects:
				  - kind: ServiceAccount
				    name: vector
				    namespace: vector
				```
				"""
		}

		kubernetes_local_node: {
			title: "Scraping only the local node"
			body: """
				When Vector runs as a DaemonSet, set `use_self_node_only: true` so that each Vector
				instance only scrapes the Pods on its own node. Vector reads the node name from the
				`VECTOR_SELF_NODE_NAME` environment variable, or from `self_node_name`. Set the
				variable from the Pod spec:

				```yaml
				env:
				  - name: VECTOR_SELF_NODE_NAME
				    valueFrom:
				      fieldRef:
				        fieldPath: spec.nodeName
				```
				"""
		}
	}

	output: metrics: {
		_extra_tags: {
			"instance": {
				description: "The host:port of the scraped instance. Only present if `instance_tag` is set."
				examples:    ["localhost:9090"]
				required:    false
			}
			"endpoint": {
				description: "Any endpoint of the scraped instance. Only present if `endpoint_tag` is set."
				examples:    ["http://localhost:9090/metrics"]
				required:    false
			}
			"namespace": {
				description: "The namespace of the scraped Pod. Only present for targets discovered from Kubernetes."
				examples:    ["monitoring"]
				required:    false
			}
			"pod": {
				description: "The name of the scraped Pod. Only present for targets discovered from Kubernetes."
				examples:    ["node-exporter-7d9c4"]
				required:    false
			}
			"node": {
				description: "The node the scraped Pod runs on. Only present for targets discovered from Kubernetes."
				examples:    ["node-01"]
				required:    false
			}
			"container": {
				description: "The container that declares the scraped port. Only present for targets discovered from Kubernetes."
				examples:    ["exporter"]
				required:    false
			}
		}

		counter: output._passthrough_counter & {
			tags: _extra_tags
		}
		gauge: output._passthrough_gauge & {
			tags: _extra_tags
		}
		histogram: output._passthrough_histogram & {
			tags: _extra_tags
		}
		summary: output._passthrough_summary & {
			tags: _extra_tags
		}
	}

	telemetry: metrics: {
		http_client_responses_total:                                components.sources.internal_metrics.output.metrics.http_client_responses_total
		http_client_response_rtt_seconds:                           components.sources.internal_metrics.output.metrics.http_client_response_rtt_seconds
		prometheus_http_discovery_refreshes_total:                  components.sources.internal_metrics.output.metrics.prometheus_http_discovery_refreshes_total
		prometheus_http_discovery_targets:                          components.sources.internal_metrics.output.metrics.prometheus_http_discovery_targets
		prometheus_kubernetes_service_discovery_targets_discovered: components.sources.internal_metrics.output.metrics.prometheus_kubernetes_service_discovery_targets_discovered
	}
}
