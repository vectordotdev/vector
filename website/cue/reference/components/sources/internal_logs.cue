package metadata

components: sources: internal_logs: {
	title:       "Internal Logs"
	description: "The internal logs source exposes all log and trace messages emitted by the running Vector instance."

	classes: {
		delivery:         "at_least_once"
		deployment_roles: ["aggregator", "daemon", "sidecar"]
		development:      "stable"
		egress_method:    "stream"
		stateful:         false
	}

	features: {
		acknowledgements: false
		collect: {
			checkpoint: enabled: false
			from: service: {
				name:     "Vector instance"
				thing:    "a \(name)"
				url:      urls.vector_docs
				versions: ">= 0.12.0"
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

	configuration: generated.components.sources.internal_logs.configuration

	output: logs: line: {
		description: "An individual log or trace message."
		fields: {
			message: {
				description: "The textual message for this log or trace."
				required:    true
				type: string: {
					examples: ["Vector has started."]
				}
			}
			source_type: {
				description: "The name of the source type."
				required:    true
				type: string: {
					examples: ["internal_logs"]
				}
			}
			timestamp: fields._current_timestamp & {
				description: "The exact time the log or trace was generated."
			}
			host: fields._local_host
			pid: {
				description: "The process ID of the Vector instance."
				required:    true
				type: uint: {
					examples: [4232]
					unit:     null
				}
			}
			"*": {
				description: "Each field from the original message is copied into the event."
				required:    true
				type: "*": {}
			}
			metadata: {
				description: "Metadata from the source log or trace event."
				required:    true
				type: object: {
					examples: []
					options: {
						kind: {
							description: "What kind of call site caused this log or trace."
							required:    true
							type: string: {
								enum: {
									event: "The call site is an event."
									span:  "The call site is a span."
								}
							}
						}
						level: {
							description: "The level of verbosity of the described span or event."
							required:    true
							type: string: {
								enum: {
									TRACE: "Designates very low priority, often extremely verbose, information."
									DEBUG: "Designates lower priority information."
									INFO:  "Designates useful information."
									WARN:  "Designates hazardous situations."
									ERROR: "Designates very serious errors."
								}
							}
						}
						module_path: {
							description: "The path to the internal module where the span occurred"
							required:    true
							type: string: {
								examples: ["vector::internal_events::heartbeat"]
							}
						}
						target: {
							description: "Describes the part of the system where the span or event that this metadata describes occurred."
							required:    true
							type: string: {
								examples: ["vector"]
							}
						}
					}
				}
			}
		}
	}

	how_it_works: {
		limited_logs: {
			title: "Logs are limited by the `level` option"
			body: """
				If the `level` option is unset, the source receives the log messages selected by the
				log filter Vector was started with, set by the `VECTOR_LOG` environment variable and
				the `--quiet` and `--verbose` command-line options, including any target-specific
				directives.

				If `level` is set, the source receives log messages at that level and above,
				independently of the startup log filter. For example, logs can be collected by such a
				source even when console logging is disabled entirely with `VECTOR_LOG=off`.

				The one exception is early startup: the handful of log events emitted before the
				configuration has been loaded are captured at the startup log level, with a floor of
				`info`. Exposing `debug` or `trace` events from early startup therefore additionally
				requires starting Vector with a verbose startup log level (for example,
				`VECTOR_LOG=debug`).
				"""
		}
	}
}
