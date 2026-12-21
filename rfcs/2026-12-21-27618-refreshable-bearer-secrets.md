# RFC 27618 - 2026-12-21 - Refreshable bearer secrets

Short-lived access tokens expire while Vector is running. HTTP and OTLP/HTTP
sinks can use the existing secrets system to renew bearer tokens and apply
replacements to subsequent requests without a topology reload.

## Context

- Google Cloud OTLP motivates direct delivery with short-lived Google access
  tokens. [Issue #27618](https://github.com/vectordotdev/vector/issues/27618)
- The original secrets RFC anticipated expiry metadata from executable
  backends. [Secrets RFC](2022-02-24-11552-dd-agent-style-secret-management.md)
  · [Issue #12585](https://github.com/vectordotdev/vector/issues/12585)
- The config loader parses YAML, TOML, and JSON into a value tree before
  substituting secret strings.
  [Parse-first interpolation RFC](2026-06-09-parse-first-config-interpolation.md)

## Scope

### In scope

- Whole-value secret references in the bearer token field of the `http`
  and `opentelemetry` HTTP sinks.
- Refresh timing from the existing `exec` backend, a shared cache, and
  propagation to outbound requests.

### Out of scope

Migration of existing GCP components, OTLP/gRPC authentication, and credentials
that require rebuilding a client or listener belong to follow-up work.

## Motivation

A bearer token fetched during config load is usable until it expires. A pipeline
exporting OTLP directly to Google Cloud can then fail to deliver until Vector
reloads its configuration. A collector can handle renewal, or an external helper
can fetch another token and trigger a reload. An existing secrets executable
already knows how to obtain the credential. Vector needs to invoke it again and
use the replacement on later sends.

## Proposal

### User experience

Use the existing bearer strategy and point the token field at a secrets
backend. Here, the executable obtains a token using Google Application Default
Credentials and reports its expiry. A helper for another issuer uses the same
Vector configuration shape.

```yaml
secret:
  google:
    type: exec
    command: ["/usr/local/bin/google-adc-secrets"]

sources:
  internal_metrics:
    type: internal_metrics

sinks:
  google_otlp:
    type: opentelemetry
    inputs: [internal_metrics]
    protocol: http
    uri: https://telemetry.googleapis.com/v1/metrics
    encoding:
      codec: otlp
    auth:
      strategy: bearer
      token: "SECRET[google.access_token]"
    request:
      headers:
        x-goog-user-project: example-project
```

An exec response can include two optional RFC 3339 timestamps per key.
`expires_at` is the hard deadline for using the value. `refresh_at` tells
Vector when to request a replacement. An expiry alone is enough to schedule
refresh. With neither timestamp, the value is a config-time snapshot.

```json
{
  "access_token": {
    "value": "<access token>",
    "error": null,
    "expires_at": "2026-12-21T13:00:00Z"
  }
}
```

For an hour-long token obtained at 12:00 UTC, Vector asks for a replacement at
12:55 UTC when the helper supplies no refresh time. A literal token is fixed.

### Implementation

**Preserve the whole-value secret reference.** After environment interpolation
and structural merging, identify a whole-value `SECRET[backend.key]` in the
supported bearer token field before secret substitution. Carry the reference
through config compilation. Embedded references and build-time fields use the
existing string substitution path. A configuration reload that changes the
reference or backend configuration rebinds the affected consumers.

**Share a refresh worker per active backend and key.** Seed the registry from
the existing batched retrieval path. Use `refresh_at` when supplied. For an
expiry without a refresh time, schedule ahead by five minutes capped at 10% of
the remaining lifetime. Clamp a refresh time at or after expiry to that default.
Back off on fetch failures and responses already due for refresh. Keep the last
usable value while retrying, and stop the worker when the last consumer leaves.

**Publish snapshots with Tokio `watch`.** The shared secret snapshot contains
the value and timing metadata. The HTTP binding subscribes to it, builds a
validated and sensitive `Authorization` header once per update, and publishes a
prepared snapshot using the same `watch` primitive. A send reads only the
prepared snapshot.

**Read once per send attempt.** Briefly borrow the prepared snapshot, check hard
expiry when present, clone the header, and release the borrow before sending.
Retries and HTTP health checks use the same binding. If a value is missing or
expired, wait for a usable snapshot within the applicable request or health
check deadline. Return an authentication error if the deadline elapses.
Diagnostics identify the backend, key, and error category with token values
redacted.

## Alternatives

- **Poll in each sink.** A shared worker avoids duplicate calls when multiple
  sinks use the same token and centralizes expiry and retry policy.
- **Reload the topology on rotation.** A live reference lets the next send use
  the replacement without rebuilding the sink.
- **Add a provider-specific auth strategy or token-file field.** A provider
  strategy can expose issuer-specific options. A secrets backend makes the
  refresh policy available to other issuers and consumers.
  [OAuth 2.0 client-credentials PR](https://github.com/vectordotdev/vector/pull/27306)
  · [Token-file PR](https://github.com/vectordotdev/vector/pull/20138)
- **Use an atomic slot for the HTTP snapshot.** An atomic load avoids the
  synchronous read lock. One `watch` implementation also supports consumers
  that wait for updates. Measure its read cost under realistic concurrency.

## Outstanding questions

- Can the [OAuth 2.0 client-credentials proposal](https://github.com/vectordotdev/vector/pull/27306)
  use the shared expiry policy once it has a token source?

## Plan of attack

- [ ] Extend exec response decoding and preserve live bearer references. Cover
  literal, embedded, and whole-value tokens, config merges, and backend changes
  on reload.
- [ ] Add shared refresh and HTTP header publication. Check that consumers share
  one fetch, valid tokens survive transient failures, expired tokens are
  rejected, and retries pick up the new header.
- [ ] Exercise OTLP/HTTP with a short-lived credential. Compare allocations and
  request latency against current bearer auth under concurrent batched sends,
  including during rotation.

## Future improvements

Move existing GCP request-based components onto the shared worker. Let the
Pub/Sub source subscribe to proactive updates and reopen its long-lived stream
after rotation. This allows removal of the GCP-specific
`spawn_regenerate_token()` loop. File backends can provide a reread deadline
or signal an external rotation through the same registry.
