package metadata

generated: components: sources: snmp: configuration: {
	community: {
		description: """
			The community string used to authenticate with the agents.

			Only allowed with SNMP versions `v1` and `v2c`. By default, `public` is used.
			"""
		required: false
		type: string: examples: [
			"public"
		]
	}
	endpoint_tag: {
		description: """
			The name of the tag that holds the endpoint of the polled agent.

			The tag value is the endpoint exactly as configured. If set to an empty string, the tag is
			not added.
			"""
		required: false
		type: string: default: "endpoint"
	}
	endpoints: {
		description: """
			SNMP agents to poll.

			Each endpoint is a host name or IP address with an optional port, optionally prefixed with
			`udp://`. The port defaults to `161`. Only UDP is supported. Credentials such as
			`public@host` are rejected: set them in `community` or `usm`.
			"""
		required: true
		type: array: items: type: string: examples: ["udp://192.168.1.1:161", "10.0.0.2", "[2001:db8::1]:1161"]
	}
	fields: {
		description: """
			Scalar values to fetch with SNMP GET.

			Each value is emitted as a metric named after the field, unless the field is a tag.
			Fields marked as tags are added to every scalar metric from the same agent, and to table
			metrics that list them in `inherit_tags`.

			Exactly one of `fields` or `tables` must be set.
			"""
		required:              false
		required_one_of:       ["fields", "tables"]
		required_one_of_group: "fields_or_tables"
		type: array: {
			default: []
			items: type: _schemaDefinitions["vector::sources::snmp::config::FieldConfig"]
		}
	}
	max_repetitions: {
		description: """
			The maximum number of variable bindings to request in each GETBULK request while walking a
			table.

			Only used with SNMP versions `v2c` and `v3`. Version `v1` walks tables with GETNEXT, which
			returns one variable binding per request.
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
		description: """
			The number of times a failed request is retried.

			If the agent does not respond to the first request of a poll or to any of its retries, it is
			considered unreachable, and the rest of the poll is skipped.
			"""
		required: false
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
		description: """
			The timeout for each SNMP request.

			A request that times out is retried up to `retries` times.
			"""
		required: false
		type: float: {
			default: 5.0
			unit:    "seconds"
		}
	}
	tables: {
		description: """
			Tables to walk.

			Each table row produces one metric per non-tag column. Metric names are the table name and
			the column name joined with an underscore.

			Exactly one of `fields` or `tables` must be set.
			"""
		required:              false
		required_one_of:       ["fields", "tables"]
		required_one_of_group: "fields_or_tables"
		type: array: {
			default: []
			items: type: object: options: {
				columns: {
					description: "The columns to walk."
					required:    true
					type: array: items: type: _schemaDefinitions["vector::sources::snmp::config::FieldConfig"]
				}
				index_tag: {
					description: """
						The name of the tag that holds the row index.

						The index is the part of each returned OID after the column OID, in dotted form.
						If set to an empty string, the tag is not added.
						"""
					required: false
					type: string: default: "index"
				}
				inherit_tags: {
					description: "Names of scalar fields marked as tags to add to every metric of this table."
					required:    false
					type: array: {
						default: []
						items: type: string: examples: ["sys_name"]
					}
				}
				name: {
					description: "The name of the table, used as the prefix of its metric names."
					required:    true
					type: string: examples: ["interface"]
				}
			}
		}
	}
	tags: {
		description: "Tags added to every metric emitted by the source."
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
			User-based Security Model (USM) settings for SNMP version 3.

			`SNMPv3` security settings.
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
					md5:    "HMAC-MD5-96."
					sha1:   "HMAC-SHA-96."
					sha224: "HMAC-SHA-224."
					sha256: "HMAC-SHA-256."
					sha384: "HMAC-SHA-384."
					sha512: "HMAC-SHA-512."
				}
			}
			context_name: {
				description: "The context name."
				required:    false
				type: string: examples: ["vlan-10"]
			}
			key_extension: {
				description: """
					The method used to extend a localized privacy key when it is shorter than the privacy
					protocol requires.

					Required for `aes192` with `md5` or `sha1`, and for `aes256` with `md5`, `sha1`, or `sha224`.
					It has no effect with other protocols. Agents differ in which method they implement, so set
					this to match the agent.
					"""
				required: false
				type: string: enum: {
					blumenthal: "The method from draft-blumenthal-aes-usm-04, used by Net-SNMP and most agents."
					reeder:     "The method from draft-reeder-snmpv3-usm-3desede-00, used by some Cisco devices."
				}
			}
			privacy_password: {
				description: """
					The privacy (encryption) password.

					Required when `security_level` is `auth_priv`.
					"""
				required: false
				type: string: examples: ["${SNMP_PRIV_PASSWORD}"]
			}
			privacy_protocol: {
				description: """
					The privacy (encryption) protocol.

					Required when `security_level` is `auth_priv`.
					"""
				required: false
				type: string: enum: {
					aes128: "AES-128 in CFB mode."
					aes192: "AES-192 in CFB mode."
					aes256: "AES-256 in CFB mode."
					des:    "DES in CBC mode."
				}
			}
			security_level: {
				description: "The security level."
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
		description: "The SNMP protocol version to use."
		required:    false
		type: string: {
			default: "v2c"
			enum: {
				v1:  "SNMP version 1."
				v2c: "SNMP version 2c."
				v3:  "SNMP version 3, using the User-based Security Model configured in `usm`."
			}
		}
	}
}
