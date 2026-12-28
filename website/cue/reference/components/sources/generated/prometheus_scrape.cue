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
	targets: {
		description: """
			Groups of targets to scrape metrics from.

			Combine `static` URLs, `http` discovery endpoints, and one `kubernetes` Pod discovery group.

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
					http: {
						description: "Discover scrape targets from a Prometheus HTTP service discovery endpoint."
						required:    true
						type: object: options: {
							auth: {
								description: """
									Configuration of the authentication strategy for HTTP requests.

									HTTP authentication should be used with HTTPS only, as the authentication credentials are passed as an
									HTTP header without any additional encryption beyond what is provided by the transport itself.
									"""
								required: false
								type:     _schemaDefinitions["core::option::Option<vector::http::Auth>"]
							}
							headers: {
								description: "Headers sent only to the discovery service."
								required:    false
								type:        _schemaDefinitions["derived::46bb095c824810f857f5c4c8"]
							}
							proxy: {
								description: "Overrides the source proxy settings for discovery requests."
								required:    false
								type:        _schemaDefinitions["vector_core::config::proxy::ProxyConfig"]
							}
							refresh_interval_secs: {
								description: "Time between discovery requests. Must be positive."
								required:    false
								type: uint: {
									default: 60
									unit:    "seconds"
								}
							}
							timeout_secs: {
								description: "Timeout for the discovery request, including reading the response. Must be positive."
								required:    false
								type: uint: {
									default: 5
									unit:    "seconds"
								}
							}
							tls: {
								description: "TLS configuration."
								required:    false
								type:        _schemaDefinitions["core::option::Option<vector_core::tls::settings::TlsConfig>"]
							}
							url: {
								description: "Absolute HTTP or HTTPS URL returning a JSON array of Prometheus target groups."
								required:    true
								type: string: examples: ["https://inventory.example.com/targets"]
							}
						}
					}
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
