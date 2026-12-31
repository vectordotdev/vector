package metadata

components: sources: snmp_trap: {
	_port: 162

	title: "SNMP Trap"

	classes: {
		delivery:         "best_effort"
		deployment_roles: ["aggregator"]
		development:      "beta"
		egress_method:    "stream"
		stateful:         false
	}

	features: {
		auto_generated:   true
		acknowledgements: false
		multiline: enabled: false
		receive: {
			from: {
				service: services.snmp

				interface: socket: {
					api: {
						title: "SNMP"
						url:   urls.snmp
					}
					direction: "incoming"
					port:      _port
					protocols: ["udp"]
					ssl:       "disabled"
				}
			}
			receive_buffer_bytes: enabled: true
			keepalive: enabled:            false
			tls: enabled:                  false
		}
	}

	support: {
		requirements: []
		warnings: [
			"SNMPv1 and SNMPv2c send community strings in cleartext. Restrict access to the UDP listener to trusted networks. A community allowlist cannot authenticate the sender.",
		]
	}

	installation: {
		platform_name: null
	}

	configuration: generated.components.sources.snmp_trap.configuration

	output: logs: trap: {
		description: "An individual SNMP trap event"
		fields: {
			snmp_version: {
				description: "The SNMP version of the notification message."
				required:    true
				type: string: {
					examples: ["1", "2c"]
				}
			}
			pdu_type: {
				description: "The SNMP notification PDU type."
				required:    true
				type: string: {
					examples: ["trap_v1", "trap_v2"]
				}
			}
			source_address: {
				description: "The IP address and port of the UDP peer that sent the notification."
				required:    true
				type: string: {
					examples: ["192.168.1.100:49152"]
				}
			}
			enterprise_oid: {
				description: "The enterprise OID identifying the device type (SNMPv1 only)."
				required:    false
				type: string: {
					examples: ["1.3.6.1.4.1.8072.3.2.10"]
				}
			}
			agent_address: {
				description: "The IP address of the SNMP agent (SNMPv1 only)."
				required:    false
				type: string: {
					examples: ["192.168.1.100"]
				}
			}
			generic_trap: {
				description: "The generic trap type (SNMPv1 only). Values: 0=coldStart, 1=warmStart, 2=linkDown, 3=linkUp, 4=authenticationFailure, 5=egpNeighborLoss, 6=enterpriseSpecific."
				required:    false
				type: uint: {
					examples: [0, 1, 2, 3, 4, 5, 6]
					unit:     null
				}
			}
			generic_trap_name: {
				description: "The RFC 1157 name for the generic trap type (SNMPv1 only)."
				required:    false
				type: string: {
					examples: ["coldStart", "enterpriseSpecific"]
				}
			}
			specific_trap: {
				description: "The specific trap code (SNMPv1 only)."
				required:    false
				type: int: {
					examples: [1, 2, 100]
					unit:     null
				}
			}
			trap_oid: {
				description: "The snmpTrapOID.0 value identifying the notification type. For SNMPv1 traps, this is derived from the generic and specific trap fields as described in [RFC 3584](\(urls.rfc_3584))."
				required:    true
				type: string: {
					examples: ["1.3.6.1.6.3.1.1.5.1"]
				}
			}
			request_id: {
				description: "The request ID from the notification message (SNMPv2c only)."
				required:    false
				type: int: {
					examples: [12345]
					unit:     null
				}
			}
			uptime: {
				description: "System uptime in hundredths of a second (TimeTicks) when the trap was generated."
				required:    true
				type: uint: {
					examples: [123456]
					unit:     null
				}
			}
			varbinds: {
				description: "An array of variable bindings containing OID, SNMP value type, and string value entries from the notification."
				required:    true
				type: array: items: type: object: options: {
					oid: {
						description: "The OID of the variable."
						required:    true
						type: string: {}
					}
					type: {
						description: "The parsed SNMP value type."
						required:    true
						type: string: {
							examples: ["integer", "octet_string", "object_identifier", "timeticks", "counter32"]
						}
					}
					value: {
						description: "The value of the variable, formatted as a string. Binary SNMP values are formatted as lowercase hexadecimal."
						required:    true
						type: string: {}
					}
					value_bytes_hex: {
						description: "The original bytes for OCTET STRING and other binary SNMP values, encoded as lowercase hexadecimal."
						required:    false
						type: string: {
							examples: ["001122aabbcc", "deadbeef"]
						}
					}
				}
			}
			host: {
				description: "The IP address of the peer that sent the notification. Use `host_key` to rename or suppress this field in the legacy namespace."
				required:    false
				type: string: {
					examples: ["192.168.1.100"]
				}
			}
			source_type: {
				description: "The name of the source type."
				required:    true
				type: string: {
					examples: ["snmp_trap"]
				}
			}
			message: {
				description: "A human-readable summary of the notification."
				required:    true
				type: string: {
					examples: ["SNMP trap from 192.168.1.100:49152: 1.3.6.1.6.3.1.1.5.1"]
				}
			}
			timestamp: {
				description: "The time the trap was received by Vector."
				required:    true
				type: timestamp: {}
			}
		}
	}

	examples: [
		{
			title: "SNMPv2c Trap"
			configuration: {
				address: "0.0.0.0:162"
			}
			input: "[Binary SNMP trap data]"
			output: log: {
				snmp_version:   "2c"
				pdu_type:       "trap_v2"
				source_address: "192.168.1.100:49152"
				request_id:     12345
				trap_oid:       "1.3.6.1.4.1.8072.2.3.0.1"
				uptime:         123456
				varbinds: [
					{oid: "1.3.6.1.2.1.1.3.0", type: "timeticks", value: "123456"},
					{oid: "1.3.6.1.6.3.1.1.4.1.0", type: "object_identifier", value: "1.3.6.1.4.1.8072.2.3.0.1"},
				]
				message:     "SNMP trap from 192.168.1.100:49152: 1.3.6.1.4.1.8072.2.3.0.1"
				host:        "192.168.1.100"
				source_type: "snmp_trap"
				timestamp:   "2024-01-15T10:30:00Z"
			}
		},
	]

	how_it_works: {
		snmp_versions: {
			title: "Supported SNMP Versions"
			body: """
				This source supports SNMPv1 Trap-PDUs as defined by [RFC 1157](\(urls.rfc_1157))
				and SNMPv2c SNMPv2-Trap-PDUs as defined by
				[RFC 3416](\(urls.rfc_3416)).

				SNMPv1 traps contain enterprise OID, agent address, generic trap type, and
				specific trap code fields. SNMPv2c notifications carry a trap OID and request ID
				instead. So that both versions can be handled the same way, SNMPv1 traps also
				get a `trap_oid` field derived as described in [RFC 3584](\(urls.rfc_3584)).

				Vector only receives traps. It does not poll agents or send acknowledgements.
				It drops InformRequests, requests, responses, SNMPv3 messages, and malformed
				datagrams. Each accepted datagram produces one log. UDP delivery is best effort.
				"""
		}

		community_strings: {
			title: "Community strings"
			body: """
				The optional `communities` list matches the message community byte for byte
				against the UTF-8 encoding of each configured string. Omitting the list accepts
				any community, including non-UTF-8 bytes. An empty list rejects all traps.
				A rejected community increments `component_errors_total` with
				`error_type="authentication_failed"`.

				Vector omits the message community. It replaces the values of a proxy's
				`snmpTrapCommunity.0` binding and `snmpCommunityName` column instances with
				`**REDACTED**` and omits their hex copies. Other bindings may contain sensitive data.
				"""
		}

		variable_bindings: {
			title: "Variable bindings"
			body: """
				Vector preserves numeric OIDs, wire order, and repeated names without loading
				MIBs. Each binding has an `oid`, a `type`, and a string `value`. Decimal strings
				preserve large counters without rounding. Vector encodes Opaque and binary
				OCTET STRING values as lowercase hex. For both types, `value_bytes_hex` preserves
				the original bytes even when the value is displayed as UTF-8 text.
				Gauge32 and Unsigned32 share a wire tag and both appear as `gauge32`.

				An OID can have at most 128 arcs, each an unsigned 32-bit integer.
				For v1 enterprise-specific traps, the two appended arcs must fit this limit
				and the specific code must fit an unsigned arc. Vector accepts v1 INTEGER
				values that fit a signed 64-bit integer.

				SNMPv2c traps must begin with `sysUpTime.0` (TimeTicks) and `snmpTrapOID.0`
				(OBJECT IDENTIFIER), in that order. Unsupported value tags and malformed
				bindings cause the entire trap to be dropped.
				"""
		}

		metadata: {
			title: "Sender and metadata"
			body: """
				`source_address` is the UDP peer address including the port. A proxy can make
				this different from the SNMPv1 `agent_address` carried in the packet.
				Legacy metadata paths must use event fields without array indices.
				They can share a parent, but cannot overlap one another or any trap field.
				In the Vector namespace the peer IP and summary are available at
				`%snmp_trap.host` and `%snmp_trap.message`. Vector stores the source type
				and ingestion time at `%vector.source_type` and `%vector.ingest_timestamp`.
				"""
		}

		port_privileges: {
			title: "Port Privileges"
			body: """
				The standard SNMP trap port (162) is a privileged port on Unix systems. You may
				need to run Vector with elevated privileges or use a non-privileged port
				(e.g., 1162) and configure your network to forward traps accordingly.
				"""
		}
	}

	telemetry: metrics: {
		component_received_bytes: components.sources.internal_metrics.output.metrics.component_received_bytes
	}
}
