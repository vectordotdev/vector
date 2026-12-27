package metadata

generated: components: transforms: service_graph: configuration: {
	database_name_attributes: {
		description: "Ordered attributes identifying a database on a client span."
		required:    false
		type: array: {
			default: ["db.name"]
			items: type: string: {}
		}
	}
	dimensions: {
		description: """
			Additional scalar attributes to include as client and server tags.
			Resource attributes take precedence over span attributes. Attribute names
			are preserved, so `http.method` produces `client_http.method` on clients.
			Use low-cardinality attributes to limit the number of metric series.
			"""
		required: false
		type: array: {
			default: []
			items: type: string: {}
		}
	}
	exponential_histogram_max_size: {
		description: """
			Maximum number of positive buckets in an adaptive base-2 latency histogram.
			Zero uses the explicit bounds. Values from 2 to 16384 enable exponential
			histograms for OTLP output. Other sinks always receive the stable
			explicit bounds. Memory use grows with bucket count and active series.
			"""
		required: false
		type: uint: default: 0
	}
	latency_histogram_buckets: {
		description: "Explicit upper bounds for latency histograms, in seconds."
		required:    false
		type: array: {
			default: [0.002, 0.004, 0.006, 0.008, 0.01, 0.05, 0.1, 0.2, 0.4, 0.8, 1.0, 1.4, 2.0, 5.0, 10.0, 15.0]
			items: type: float: {}
		}
	}
	max_series: {
		description: "Flush early when this many distinct label sets are buffered."
		required:    false
		type: uint: default: 10000
	}
	metrics_flush_interval_ms: {
		description: "Interval between metric flushes, in milliseconds. Zero flushes after each input event."
		required:    false
		type: uint: default: 60000
	}
	store: {
		description: "Limit and retention period for spans waiting for a peer."
		required:    false
		type: object: options: {
			max_items: {
				description: """
					Maximum number of pending endpoints. A consumer uses a slot per
					distinct link with room for a fallback parent in the first slot.
					A full store still accepts matches.
					"""
				required: false
				type: uint: default: 1000
			}
			ttl_ms: {
				description: "Maximum wait for a matching span in milliseconds, measured from arrival."
				required:    false
				type: uint: default: 2000
			}
		}
	}
	store_expiration_loop_ms: {
		description: "How often to expire unmatched spans, in milliseconds."
		required:    false
		type: uint: default: 2000
	}
	virtual_node_extra_label: {
		description: "Label which side of the edge is virtual."
		required:    false
		type: bool: default: false
	}
	virtual_node_peer_attributes: {
		description: "Ordered span attributes for missing peers. An empty list disables virtual nodes."
		required:    false
		type: array: {
			default: ["peer.service", "db.name", "db.system"]
			items: type: string: {}
		}
	}
}
