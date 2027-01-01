package metadata

generated: components: sources: prometheus_scrape: configuration: {
	auth: {
		description: """
			Configuration of the authentication strategy for HTTP requests.

			HTTP authentication should be used with HTTPS only, as the authentication credentials are passed as an
			HTTP header without any additional encryption beyond what is provided by the transport itself.
			"""
		required: false
		type:     _schemaDefinitions["core::option::Option<vector::http::Auth>"]
	}
	endpoint_tag: {
		description: """
			The tag name added to each event representing the scraped instance's endpoint.

			The tag value is the endpoint of the scraped instance. For a Unix socket, it is
			`unix:<socket_path>:<metrics_path>`, plus any query parameters.
			"""
		required: false
		type: string: {}
	}
	endpoints: {
		description: """
			Endpoints to scrape metrics from.

			Exactly one of `endpoints` or `targets` must be set.
			"""
		required:              false
		required_one_of:       ["endpoints", "targets"]
		required_one_of_group: "targets"
		type: array: {
			default: []
			items: type: {
				object: options: {
					metrics_path: {
						description: """
							The HTTP path to scrape.

							A leading `/` is added if missing.
							"""
						required: false
						type: string: {
							default:  "/metrics"
							examples: ["/metrics"]
						}
					}
					socket_path: {
						description: "The Unix socket path."
						required:    true
						type: string: examples: ["/path/to/socket"]
					}
				}
				string: examples: ["http://localhost:9090/metrics"]
			}
		}
	}
	headers: {
		description: """
			Headers to apply to the scrape requests.

			One or more values for the same header can be provided.
			"""
		required: false
		type: object: {
			examples: [{"X-My-Header": ["value1", "value2"]}]
			options: "*": {
				description: "An HTTP request header and its value(s)."
				required:    true
				type: array: items: type: string: {}
			}
		}
	}
	honor_labels: {
		description: """
			Controls how tag conflicts are handled if the scraped source has tags to be added.

			If `true`, the new tag is not added if the scraped metric has the tag already. If `false`, the conflicting tag
			is renamed by prepending `exported_` to the original name.

			This matches Prometheus' `honor_labels` configuration.
			"""
		required: false
		type: bool: default: false
	}
	instance_tag: {
		description: """
			The tag name added to each event representing the scraped instance.

			The tag value is the host and port of the scraped instance, or the socket path for a Unix
			socket.
			"""
		required: false
		type: string: {}
	}
	query: {
		description: """
			Custom parameters for the scrape request query string.

			One or more values for the same parameter key can be provided. The parameters provided in this option are
			appended to any parameters already in the scrape URLs. This option is especially useful when
			scraping the `/federate` endpoint.
			"""
		required: false
		type: object: {
			examples: [{"match[]": [#"{job="somejob"}"#, #"{__name__=~"job:.*"}"#]}]
			options: "*": {
				description: "Configuration of the query parameter value for HTTP requests."
				required:    true
				type:        _schemaDefinitions["vector::http::ParameterValue"]
			}
		}
	}
	scrape_interval_secs: {
		description: """
			The interval between scrapes. Requests are run concurrently so if a scrape takes longer
			than the interval a new scrape will be started. This can take extra resources, set the timeout
			to a value lower than the scrape interval to prevent this from happening.
			"""
		required: false
		type: uint: {
			default: 15
			unit:    "seconds"
		}
	}
	scrape_timeout_secs: {
		description: "The timeout for each scrape request."
		required:    false
		type: float: {
			default: 5.0
			unit:    "seconds"
		}
	}
	send_stale_markers: {
		description: """
			Emit Prometheus stale markers for gauges and counters from static targets.

			A missing series gets one marker on the next scrape. A failed scrape marks all
			previously seen series for that target stale. Shutdown and reload discard state.
			Discovered Kubernetes targets, histograms and summaries get no markers. Untyped
			samples are parsed as gauges. Use one sample per series per scrape.

			Scrapes of each target run sequentially. All samples use scrape time instead
			of exporter timestamps. Separate timestamp groups for the same histogram or
			summary receive consecutive milliseconds in event order. The next scrape
			starts after the latest assigned timestamp, even if the clock moves backward.
			Memory use scales with the scrape size. Ensure targets have distinct labels, for example
			with `endpoint_tag` and `honor_labels: false`.

			For `prometheus_remote_write`, set `batch.aggregate: false` to retain every sample
			and `request.concurrency: 1` to preserve request order. Transforms must preserve
			the exact NaN bits and series labels.

			Empty and absent labels match during scraping. Markers retain the last sample's
			original labels for tenant routing. After routing, the remote-write sink
			omits empty label values before grouping samples into series.

			A histogram or summary suppresses markers for matching component series.
			Route these metrics to the same tenant as their earlier scalar samples.
			Remote write evaluates tenant templates before expanding aggregates, so a
			name-based template can leave the old tenant without a marker.
			"""
		required: false
		type: bool: default: false
	}
	targets: {
		description: """
			Targets to scrape metrics from: fixed URLs, or Pods discovered automatically in Kubernetes.

			Each entry in the list configures a target group. Supported types are
			`static` (fixed URLs) and `kubernetes` (Pod annotation discovery).

			Exactly one of `endpoints` or `targets` must be set.
			"""
		required:              false
		required_one_of:       ["endpoints", "targets"]
		required_one_of_group: "targets"
		type: array: {
			default: []
			items: type: object: {
				examples: [{static: urls: ["http://localhost:9090/metrics"]}]
				options: {
					kubernetes: {
						description: "Kubernetes Pod auto-discovery via `prometheus.io/*` annotations."
						required:    false
						type: object: options: {
							annotation_prefix: {
								description: """
									Annotation prefix to read scrape configuration from.

									Defaults to `prometheus.io`, matching the de-facto Prometheus convention.
									The source reads `<prefix>/scrape`, `<prefix>/port`, `<prefix>/path`,
									`<prefix>/scheme`, and `<prefix>/param_<name>` from Pod annotations.

									Must be a DNS subdomain, as Kubernetes requires for annotation prefixes. Uppercase letters
									are allowed, as in Kubernetes annotation keys.
									"""
								required: false
								type: string: {
									default:  "prometheus.io"
									examples: ["prometheus.io"]
								}
							}
							default_path: {
								description: """
									Default scrape path when `<prefix>/path` is not set on a Pod.

									A leading `/` is added if missing. This path and the `<prefix>/path` annotation can't
									contain `?` or `#`; set query parameters with `<prefix>/param_<name>` annotations instead.
									"""
								required: false
								type: string: {
									default:  "/metrics"
									examples: ["/metrics"]
								}
							}
							default_scheme: {
								description: "Default scheme when `<prefix>/scheme` is not set on a Pod."
								required:    false
								type: string: {
									default: "http"
									enum: {
										http:  "Plain HTTP."
										https: "HTTPS."
									}
								}
							}
							extra_field_selector: {
								description: """
									Kubernetes field selector that further limits which Pods are discovered.

									When `use_self_node_only` is enabled, it is combined with `spec.nodeName=<node>`.
									"""
								required: false
								type: string: {
									default:  ""
									examples: ["metadata.namespace=monitoring"]
								}
							}
							kube_config_file: {
								description: """
									Path to a kubeconfig file.

									When unset, the source falls back to the local kubeconfig followed by
									in-cluster service-account credentials.
									"""
								required: false
								type: string: {}
							}
							label_selector: {
								description: "Kubernetes label selector that limits which Pods are discovered."
								required:    false
								type: string: {
									default:  ""
									examples: ["tier=frontend"]
								}
							}
							namespaces: {
								description: """
									Restrict discovery to specific namespaces.

									When non-empty, only Pods in the listed namespaces are watched. When
									empty, all namespaces are watched (requires cluster-wide RBAC).
									"""
								required: false
								type: array: {
									default: []
									items: type: string: examples: ["monitoring"]
								}
							}
							pod_annotation_tags: {
								description: """
									Allowlist of Pod annotations to add as metric tags.

									Tag names are derived the same way as for `pod_label_tags`.
									"""
								required: false
								type: array: {
									default: []
									items: type: string: examples: ["owner"]
								}
							}
							pod_label_tags: {
								description: """
									Allowlist of Pod labels to add as metric tags.

									Each entry is a label key. The tag name is the key with every character other than
									letters, digits, and `_` replaced by `_`, and a leading `_` added if it starts with a
									digit, so `app.kubernetes.io/name` becomes `app_kubernetes_io_name`. Default is empty to
									avoid cardinality blow-ups.
									"""
								required: false
								type: array: {
									default: []
									items: type: string: examples: ["app", "version"]
								}
							}
							role: {
								description: """
									Discovery role.

									Only `pod` is currently supported.
									"""
								required: false
								type: string: {
									default: "pod"
									enum: pod: "Discover targets from Pods."
								}
							}
							self_node_name: {
								description: """
									Override for the node name used by `use_self_node_only`.

									If unset and `use_self_node_only` is `true`, the `VECTOR_SELF_NODE_NAME`
									environment variable is read instead.
									"""
								required: false
								type: string: examples: ["node-01"]
							}
							use_self_node_only: {
								description: """
									Restrict discovery to Pods on the current node.

									When enabled, the source filters Pods by `spec.nodeName=<node>` where
									`<node>` is read from the `VECTOR_SELF_NODE_NAME` environment variable
									(or the `self_node_name` option). Use this when deploying Vector as a
									`DaemonSet`.
									"""
								required: false
								type: bool: default: false
							}
						}
					}
					static: {
						description: "A static list of scrape URLs."
						required:    true
						type: object: options: urls: {
							description: "URLs to scrape."
							required:    true
							type: array: items: type: string: examples: ["http://localhost:9090/metrics"]
						}
					}
				}
			}
		}
	}
	tls: {
		description: "TLS configuration."
		required:    false
		type:        _schemaDefinitions["core::option::Option<vector_core::tls::settings::TlsConfig>"]
	}
}
