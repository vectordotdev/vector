package metadata

components: sinks: logstash: {
	title: "Logstash"

	description: """
		Sends log events to a Logstash Beats input, or any other receiver of the Lumberjack v2
		protocol, and waits for its acknowledgement of every batch.
		"""

	classes: {
		delivery:          "at_least_once"
		development:       "beta"
		egress_method:     "batch"
		service_providers: []
		stateful:          false
	}
	features: {
		acknowledgements: true
		auto_generated:   true
		healthcheck: enabled: true
		send: {
			batch: {
				enabled:      true
				max_bytes:    10_000_000
				max_events:   2048
				timeout_secs: 1.0
			}
			compression: {
				enabled:    true
				default:    "zlib"
				algorithms: ["none", "zlib"]
				levels:     ["none", "fast", "default", "best", 0, 1, 2, 3, 4, 5, 6, 7, 8, 9]
			}
			encoding: {
				enabled: true
				codec: enabled: false
			}
			request: {
				enabled: true
				headers: false
			}
			tls: {
				enabled:                true
				can_verify_certificate: true
				can_verify_hostname:    true
				enabled_default:        false
				enabled_by_scheme:      false
			}
			to: {
				service: services.logstash

				interface: {
					socket: {
						direction: "outgoing"
						protocols: ["tcp"]
						ssl:       "optional"
					}
				}
			}
		}
	}

	support: {
		requirements: []
		warnings:     []
	}

	input: {
		logs:    true
		metrics: null
		traces:  false
	}

	configuration: generated.components.sinks.logstash.configuration

	how_it_works: {
		windows: {
			title: "Windows and acknowledgements"
			body: """
				Each batch is sent as one Lumberjack v2 window on its own connection: a window frame with the
				number of events, followed by one JSON frame per event. With compression enabled, the JSON
				frames are wrapped in a single zlib-compressed frame. The `request.concurrency` option limits
				how many windows are in flight at once.

				Each event must be an object. An event whose root is any other value, such as a string, is
				rejected and dropped.

				A batch is delivered only once the receiver acknowledges its last event. If the connection
				fails, or nothing, not even a keep-alive acknowledgement, arrives within `ack_timeout_secs`,
				the whole batch is sent again on a new connection. Events that the receiver had already
				acknowledged before the failure are sent again too, so the receiver may see duplicates.

				A window still waiting for its final acknowledgement after 5 minutes is logged as a possible
				receiver stall, and the sink keeps waiting.

				Because `ack_timeout_secs` already detects an unresponsive receiver, `request.timeout_secs`
				defaults to the largest supported value, which effectively disables it. A lower value cuts
				off windows from a receiver that is slow but still sending keep-alive acknowledgements, and
				sends them again.
				"""
		}

		timestamp_and_metadata: {
			title: "`@timestamp` and `@metadata`"
			body: """
				The sink sends each event's fields as they are, after `encoding` is applied, and adds no
				fields of its own. Elastic Beats send `@timestamp` and `@metadata` with every event, and
				Logstash pipelines often rely on them, for example to choose an Elasticsearch index from
				`[@metadata][beat]`. To add them, place a [`remap`](\(urls.vector_remap_transform)) transform
				in front of the sink:

				```yaml
				transforms:
				  add_beats_fields:
				    type: remap
				    inputs: ["my_source"]
				    source: |
				      ts = timestamp(.timestamp) ?? now()
				      ."@timestamp" = format_timestamp!(ts, format: "%Y-%m-%dT%H:%M:%S%.3fZ")
				      ."@metadata" = {"beat": "vector"}
				```
				"""
		}

		forwarding_beats: {
			title: "Forwarding events from the `logstash` source"
			body: """
				With the [`logstash` source](\(urls.vector_logstash_source)) in front, Vector can relay
				Beats traffic to one or more Logstash instances. A few things differ from an agent connected
				to Logstash directly:

				- The source adds `source_type` and `timestamp` to every event, overwriting fields of the
				  same name, and `host` where the event has none. Remove the added fields in a `remap`
				  transform to forward events as they were sent:

				  ```yaml
				  transforms:
				    remove_source_fields:
				      type: remap
				      inputs: ["my_logstash_source"]
				      source: |
				        del(.source_type)
				        ts, err = parse_timestamp(."@timestamp", "%+")
				        if err == null && ts == .timestamp {
				          del(.timestamp)
				        }
				  ```

				- Vector holds integers as signed 64-bit and floats as 64-bit. An integer beyond that range
				  arrives as a float or a string, and a float with more digits is rounded.
				- With end-to-end acknowledgements, an agent is acknowledged once its events are written to
				  every disk buffer, or delivered from every memory buffer. With memory buffers that includes
				  the wait for a batch to fill, up to `batch.timeout_secs`, and the receiver's
				  acknowledgement. The source handles only as many connections at once as Vector has worker
				  threads, each until its events are acknowledged, so with many agents use disk buffers.
				"""
		}
	}

	telemetry: metrics: {}
}
