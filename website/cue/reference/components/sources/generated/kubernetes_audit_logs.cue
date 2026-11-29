package metadata

generated: components: sources: kubernetes_audit_logs: configuration: {
	acknowledgements: {
		deprecated: true
		description: """
			Controls how acknowledgements are handled by this source.

			This setting is **deprecated** in favor of enabling `acknowledgements` at the [global][global_acks] or sink level.

			Enabling or disabling acknowledgements at the source level has **no effect** on acknowledgement behavior.

			See [End-to-end Acknowledgements][e2e_acks] for more information on how event acknowledgement is handled.

			[global_acks]: https://vector.dev/docs/reference/configuration/global-options/#acknowledgements
			[e2e_acks]: https://vector.dev/docs/architecture/end-to-end-acknowledgements/
			"""
		required: false
		type:     _schemaDefinitions["bool_or_struct::vector_core::config::SourceAcknowledgementsConfig"]
	}
	data_dir: {
		description: """
			The directory used to persist file checkpoint positions.

			By default, the global `data_dir` option is used.
			Make sure the running user has write permissions to this directory.
			"""
		required: false
		type: string: examples: ["/var/local/lib/vector/"]
	}
	exclude: {
		description: """
			Array of file patterns to exclude. Globbing is supported.

			Takes precedence over the `include` option.
			"""
		required: false
		type: array: {
			default: []
			items: type: string: examples: ["**/excluded.log"]
		}
	}
	file_key: {
		description: """
			Overrides the name of the log field used to add the file path to each event.

			Set to `""` to suppress this key.
			"""
		required: false
		type: string: {
			default: "file"
			examples: [
				"path"
			]
		}
	}
	fingerprint_lines: {
		description: """
			The number of lines to read for generating the file checksum.

			Fingerprinting reads at most 4 KiB (`4096` bytes) from the start of each file regardless of
			line length.
			"""
		required: false
		type: uint: {
			default: 1
			unit:    "lines"
		}
	}
	glob_minimum_cooldown_ms: {
		description: "The delay between file discovery calls."
		required:    false
		type: uint: {
			default: 1000
			unit:    "milliseconds"
		}
	}
	host_key: {
		description: """
			Overrides the name of the log field used to add the current host/node name to each event.

			By default, the global `log_schema.host_key` option is used.
			Set to `""` to suppress this key.
			"""
		required: false
		type: string: examples: ["hostname"]
	}
	ignore_not_found: {
		description: "Ignore missing files when fingerprinting."
		required:    false
		type: bool: default: false
	}
	ignore_older_secs: {
		description: "Ignore files with a data modification date older than the specified number of seconds."
		required:    false
		type: uint: {
			examples: [
				3600
			]
			unit: "seconds"
		}
	}
	include: {
		description: "Array of file patterns to include. Globbing is supported."
		required:    false
		type: array: {
			default: ["/var/log/kubernetes/audit/*.log"]
			items: type: string: examples: ["/var/log/kubernetes/audit/*.log"]
		}
	}
	internal_metrics: {
		description: "Configuration of internal metrics for file-based components."
		required:    false
		type:        _schemaDefinitions["vector::internal_events::file::FileInternalMetricsConfig"]
	}
	max_line_bytes: {
		description: """
			The maximum size of a line before it is discarded.

			Defaults to 3 MiB (`3_145_728` bytes) to accommodate most Kubernetes API objects logged at
			`Request` and `RequestResponse` audit levels, though `RequestResponse` list calls can be
			larger and lines over this limit are discarded (losing audit records) unless you raise it
			or enable `kube-apiserver` truncation via `--audit-log-truncate-enabled` and
			`--audit-log-truncate-max-event-size`.
			"""
		required: false
		type: uint: {
			default: 3145728
			unit:    "bytes"
		}
	}
	max_read_bytes: {
		description: "Max amount of bytes to read from a single file before switching over to the next file."
		required:    false
		type: uint: {
			default: 262144
			unit:    "bytes"
		}
	}
	offset_key: {
		description: """
			Overrides the name of the log field used to add the file offset to each event.

			Off by default; the offset is only added if this option is set.
			"""
		required: false
		type: string: examples: [
			"offset"
		]
	}
	oldest_first: {
		description: "Prioritize draining the oldest files before moving on to read data from more recent files."
		required:    false
		type: bool: default: true
	}
	read_from: {
		description: "Configures where to start reading from within newly discovered files."
		required:    false
		type: string: {
			default: "beginning"
			enum: {
				beginning: "Read from the beginning of the file."
				end:       "Start reading from the current end of the file."
			}
		}
	}
	rotate_wait_secs: {
		description: """
			How long to keep an open handle to a rotated log file.

			The default value represents no limit.
			"""
		required: false
		type: uint: {
			default: 9223372036854775807
			unit:    "seconds"
		}
	}
	self_node_name: {
		description: """
			The name of the Kubernetes Node that is running.

			Configured to use an environment variable (`VECTOR_SELF_NODE_NAME`) by default,
			falling back to the local hostname if unset or empty.
			"""
		required: false
		type: string: {
			default: "${VECTOR_SELF_NODE_NAME:-}"
			examples: ["control-plane-1"]
		}
	}
}
