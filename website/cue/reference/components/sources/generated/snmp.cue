package metadata

generated: components: sources: snmp: configuration: {
	community: {
		description: """
			The community string to use with SNMP `v1` and `v2c`.

			Defaults to `public`. Not allowed with `v3`.
			"""
		required: false
		type: string: examples: [
			"public"
		]
	}
	endpoint_tag: {
		description: """
			The name of the tag that shows which device a metric came from.

			The tag value is the endpoint, as written in `endpoints`. If set to an empty string, the tag is
			not added.
			"""
		required: false
		type: string: default: "endpoint"
	}
	endpoints: {
		description: """
			The devices to poll.

			Each endpoint is a host name or IP address, with an optional port. The default port is `161`.
			"""
		required: true
		type: array: items: type: string: examples: ["udp://192.168.1.1:161", "10.0.0.2", "[2001:db8::1]:1161"]
	}
	fields: {
		description: """
			Single values to collect from each device, such as its name or uptime.

			Set `fields`, `tables`, or both.
			"""
		required: false
		type: array: {
			default: []
			items: type: _schemaDefinitions["vector::sources::snmp::config::FieldConfig"]
		}
	}
	max_repetitions: {
		description: """
			The number of values to request at a time when reading a table.

			Higher values read large tables with fewer requests. Use a lower value if a device has trouble
			with large responses. This has no effect with SNMP `v1`.
			"""
		required: false
		type: uint: default: 10
	}
	namespace: {
		description: """
			The namespace for the metrics emitted by the source.

			If set to an empty string, no namespace is added to the metrics.
			"""
		required: false
		type: string: default: "snmp"
	}
	retries: {
		description: "The number of times to retry a failed request."
		required:    false
		type: uint: default: 3
	}
	scrape_interval_secs: {
		description: "The interval between polls."
		required:    false
		type: uint: {
			default: 15
			unit:    "seconds"
		}
	}
	scrape_timeout_secs: {
		description: "The time to wait for a response before a request is retried."
		required:    false
		type: float: {
			default: 5.0
			unit:    "seconds"
		}
	}
	tables: {
		description: """
			Tables to collect from each device, such as its network interfaces.

			Each table row produces one metric for every column that is not a tag.

			Set `fields`, `tables`, or both.
			"""
		required: false
		type: array: {
			default: []
			items: type: object: options: {
				columns: {
					description: "The columns to collect."
					required:    true
					type: array: items: type: _schemaDefinitions["vector::sources::snmp::config::FieldConfig"]
				}
				index_tag: {
					description: """
						The name of the tag that shows which table row a metric came from.

						The tag value is the SNMP index of the row, such as an interface number. If set to an empty
						string, the tag is not added.
						"""
					required: false
					type: string: default: "index"
				}
				inherit_tags: {
					description: """
						Tags from `fields` to add to the metrics of this table.

						List the names of fields that have `is_tag` set.
						"""
					required: false
					type: array: {
						default: []
						items: type: string: examples: ["sys_name"]
					}
				}
				name: {
					description: """
						The name of the table.

						Metric names start with the table name.
						"""
					required: true
					type: string: examples: ["interface"]
				}
			}
		}
	}
	tags: {
		description: "Tags to add to every metric."
		required:    false
		type: object: {
			examples: [{site: "dc1"}]
			options: "*": {
				description: "A tag name and its value."
				required:    true
				type: string: {}
			}
		}
	}
	usm: {
		description: """
			Security settings for SNMP `v3`.

			Required when `version` is `v3`. Not allowed with other versions.
			"""
		required: false
		type: object: options: {
			auth_password: {
				description: """
					The authentication password.

					Required when `security_level` is `auth_no_priv` or `auth_priv`.
					"""
				required: false
				type: string: examples: ["${SNMP_AUTH_PASSWORD}"]
			}
			auth_protocol: {
				description: """
					The authentication protocol.

					Required when `security_level` is `auth_no_priv` or `auth_priv`.
					"""
				required: false
				type: string: enum: {
					md5:    "MD5."
					sha1:   "SHA-1."
					sha224: "SHA-224."
					sha256: "SHA-256."
					sha384: "SHA-384."
					sha512: "SHA-512."
				}
			}
			context_name: {
				description: "The context name. Only needed if the device requires one."
				required:    false
				type: string: examples: ["vlan-10"]
			}
			key_extension: {
				description: """
					The method for extending an encryption key that is too short for the encryption protocol.

					Required for `aes192` with `md5` or `sha1`, and for `aes256` with `md5`, `sha1`, or `sha224`.
					Set it to the method your device uses.
					"""
				required: false
				type: string: enum: {
					blumenthal: "The Blumenthal method, used by Net-SNMP and most devices."
					reeder:     "The Reeder method, used by some Cisco devices."
				}
			}
			privacy_password: {
				description: """
					The encryption password.

					Required when `security_level` is `auth_priv`.
					"""
				required: false
				type: string: examples: ["${SNMP_PRIV_PASSWORD}"]
			}
			privacy_protocol: {
				description: """
					The encryption protocol.

					Required when `security_level` is `auth_priv`.
					"""
				required: false
				type: string: enum: {
					aes128: "AES-128."
					aes192: "AES-192."
					aes256: "AES-256."
					des:    "DES."
				}
			}
			security_level: {
				description: "Whether to use authentication and encryption."
				required:    false
				type: string: {
					default: "auth_no_priv"
					enum: {
						auth_no_priv:    "Authentication without encryption."
						auth_priv:       "Authentication and encryption."
						no_auth_no_priv: "No authentication and no encryption."
					}
				}
			}
			username: {
				description: "The user name."
				required:    true
				type: string: examples: ["monitor"]
			}
		}
	}
	version: {
		description: "The SNMP version to use."
		required:    false
		type: string: {
			default: "v2c"
			enum: {
				v1:  "SNMP v1."
				v2c: "SNMP v2c."
				v3:  "SNMP v3. Requires `usm`."
			}
		}
	}
}
