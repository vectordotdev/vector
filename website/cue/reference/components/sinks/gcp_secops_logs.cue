package metadata

components: sinks: gcp_secops_logs: {
	title: "Google SecOps Logs"

	classes: {
		delivery:          "at_least_once"
		development:       "beta"
		egress_method:     "batch"
		service_providers: ["GCP"]
		stateful:          false
	}

	features: {
		auto_generated:   true
		acknowledgements: true
		healthcheck: enabled: true
		send: {
			batch: {
				enabled:      true
				max_bytes:    4_000_000
				timeout_secs: 15.0
			}
			compression: {
				enabled:    true
				default:    "none"
				algorithms: ["gzip"]
				levels:     ["none", "fast", "default", "best", 0, 1, 2, 3, 4, 5, 6, 7, 8, 9]
			}
			encoding: {
				enabled: true
				codec: {
					enabled: true
					framing: false
					enum:    ["json", "text"]
				}
			}
			proxy: enabled: true
			request: {
				enabled:        true
				rate_limit_num: 1000
				headers:        false
			}
			tls: {
				enabled:                true
				can_verify_certificate: true
				can_verify_hostname:    true
				enabled_default:        true
				enabled_by_scheme:      true
			}
			to: {
				service: services.gcp_chronicle

				interface: {
					socket: {
						api: {
							title: "Chronicle API logs.import"
							url:   "https://cloud.google.com/chronicle/docs/reference/rest/v1/projects.locations.instances.logTypes.logs/import"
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
		requirements: [
			"""
				The principal needs the `chronicle.logs.import` permission on the Google SecOps
				instance to send logs. The healthcheck reads the instance, which needs
				`chronicle.instances.get`. The Chronicle API Editor and Admin roles have both. A
				principal on a custom role without `chronicle.instances.get` fails the healthcheck
				with a 403; for such a principal, set `healthcheck.enabled = false` on the sink.
				""",
			"""
				The Chronicle API (`chronicle.googleapis.com`) must be enabled in the Google Cloud
				project that is bound to the Google SecOps instance (`project_id`).
				""",
		]
		warnings: [
			"""
				Service accounts and keys for the legacy Ingestion API (for example `malachite-*`
				accounts) do not work with the Chronicle API. Create a service account in the
				project that is bound to the instance. API keys are not supported.
				""",
			"""
				Requests carry an OAuth token, so `endpoint` must use `https`. `http` is accepted
				only for a loopback host, such as a local test server, and such requests never use a
				proxy.
				""",
			"""
				Token requests for a `credentials_path` key file use a separate HTTP client, not this
				sink's `proxy` and `tls` settings. If they need a proxy, set the `HTTPS_PROXY` (and
				`NO_PROXY`) environment variables. If they need a custom CA, add it to the system
				trust store (for example with `SSL_CERT_FILE` on Linux).
				""",
			"""
				Without `credentials_path` and `GOOGLE_APPLICATION_CREDENTIALS`, the sink gets its token
				from the GCE or GKE metadata server. That request is plain `http` to
				`metadata.google.internal`. It uses the `HTTP_PROXY` and `NO_PROXY` environment
				variables (the lowercase `http_proxy` and `no_proxy` win when set), not the `proxy`
				option. When an http proxy is set, `NO_PROXY` must include `metadata.google.internal`
				(or a suffix such as `.google.internal`), or the token request goes to the proxy.
				""",
		]
	}

	configuration: generated.components.sinks.gcp_secops_logs.configuration

	input: {
		logs:    true
		metrics: null
		traces:  false
	}

	how_it_works: {
		locations: {
			title: "Locations and endpoints"
			body: """
				`location` is part of the request path (`locations/{location}`) and, by default, of
				the host name: `https://{location}-chronicle.googleapis.com`. The documented
				locations are `us`, `eu`, `europe`, `africa-south1`, `asia-east1`, `asia-northeast1`,
				`asia-northeast3`, `asia-south1`, `asia-southeast1`, `asia-southeast2`,
				`australia-southeast1`, `europe-central2`, `europe-west2`, `europe-west3`,
				`europe-west6`, `europe-west9`, `europe-west12`, `me-central1`, `me-central2`,
				`me-west1`, `northamerica-northeast2` and `southamerica-east1`. A new location needs
				no Vector change.

				Set `endpoint` to use another origin, such as a regional `rep` endpoint or a Private
				Service Connect address. `endpoint` replaces only the scheme, host and port.
				"""
		}
		request_size: {
			title: "Request size"
			body: """
				The Chronicle API documents a 4 MB request limit. `batch.max_bytes` measures events in
				memory, and base64 encoding makes each log larger, so the sink splits a batch into
				several requests of at most 4,000,000 bytes. With `compression` set, a request is sent
				uncompressed if compression would make it larger than that. A single log that does not
				fit in one request is rejected and counted as a discarded event.

				An event whose timestamp is outside the years 1 to 9999 is also rejected and counted
				as a discarded event, because the Chronicle API rejects the whole request otherwise.
				"""
		}
		retries: {
			title: "Retries"
			body: """
				The sink retries transport errors, timeouts, and HTTP 401, 408, 429 and 5xx responses
				(except 501). Other responses, such as 400, 403 and 404, reject the events.

				Each retry waits for the larger of the `request.retry_*` back-off and a minimum from
				the Chronicle API documentation: 1 second after most errors, and after a 429, 30
				seconds that double with each consecutive 429 (60, 120, 240 seconds) up to the larger
				of 300 seconds and `request.retry_max_duration_secs`. With `retry_jitter_mode` set to
				`Full`, up to 20% is added to the 429 minimum, so with the defaults a throttled request
				can wait up to 360 seconds. `request.retry_attempts` still limits the number of
				retries.

				As in other Vector sinks, `request.rate_limit_num` limits the requests that start in
				each `request.rate_limit_duration_secs` window. Retries of a request do not count
				against it.
				"""
		}
	}
}
