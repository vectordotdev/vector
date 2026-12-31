package metadata

components: sinks: azure_logs_ingestion: {
	title: "Azure Logs Ingestion"

	description: """
		This sink uses the Azure Monitor Logs Ingestion API to send log events to a Log Analytics Workspace.

		The `azure_identity` crate is used for authentication, which supports standard Azure authentication types
		(Service Principal, Managed Identity, Workload Identity, Azure CLI, etc.). However, because this crate
		implements `DefaultAzureCredential` differently to other language SDKs, the authentication type must be
		explicitly configured: either using `azure_tenant_id`, `azure_client_id`, `azure_client_secret`, or selecting
		one of the `azure_credential_kind` options.
		"""

	classes: {
		delivery:          "at_least_once"
		development:       "beta"
		egress_method:     "batch"
		service_providers: ["Azure"]
		stateful:          false
	}

	features: {
		auto_generated:   true
		acknowledgements: true
		healthcheck: enabled: true
		send: {
			batch: {
				enabled:      true
				max_bytes:    10_000_000
				timeout_secs: 1.0
			}
			compression: {
				enabled:    true
				default:    "none"
				algorithms: ["none", "gzip"]
				levels:     ["none", "fast", "default", "best", 0, 1, 2, 3, 4, 5, 6, 7, 8, 9]
			}
			encoding: {
				enabled: true
				codec: enabled: false
			}
			proxy: enabled:   true
			request: enabled: false
			tls: {
				enabled:                true
				can_verify_certificate: true
				can_verify_hostname:    true
				enabled_default:        true
				enabled_by_scheme:      true
			}
			to: {
				service: services.azure_logs_ingestion

				interface: {
					socket: {
						api: {
							title: "Azure Monitor Logs Ingestion API"
							url:   urls.azure_logs_ingestion_endpoints
						}
						direction: "outgoing"
						protocols: ["http"]
						ssl:       "required"
					}
				}
			}
		}
	}

	support: {
		requirements: []
		warnings:     []
	}

	configuration: generated.components.sinks.azure_logs_ingestion.configuration

	input: {
		logs:    true
		metrics: null
		traces:  false
	}
}
