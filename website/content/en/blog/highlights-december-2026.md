---
title: Highlights - December 2026
short: Highlights - December 2026
description: Discover Kubernetes workloads, send native events to OpenTelemetry, and do more with your metrics in Vector.
authors: [ "pront" ]
date: "2026-12-15"
badges:
  type: announcement
  domains: [ "dev" ]
tags: [ "features", "dev", "ci", "guides" ]
---

_Since our [July highlights]({{< ref "/blog/highlights-july-2026" >}}), Vector has shipped eight releases, from `0.57` through `0.64`. You can now discover Kubernetes workloads to scrape, send native events to OTLP/gRPC collectors, and change metric values directly in VRL. Here are a few ways those changes can help your pipelines._

## Features

### Sources

{{< changelog-card >}}

#### Scrape Kubernetes workloads as they come and go

You can now scrape metrics from annotated Kubernetes Pods as they are created and removed. The `prometheus_scrape` source discovers Pods through the Kubernetes API, follows their scrape annotations, and adds Pod metadata to the metrics.

This addresses a longstanding [community request for automatic discovery](https://github.com/vectordotdev/vector/issues/2303). You can limit discovery by namespace or label selector and combine discovered Pods with static targets. [#26013](https://github.com/vectordotdev/vector/pull/26013) delivers the first discovery role: Pods.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Keep Kafka consumption moving after a rebalance

Your Kafka pipeline can recover from a rebalance even when sink backpressure has delayed acknowledgements. [#26438](https://github.com/vectordotdev/vector/pull/26438) fixes a case where a reassigned partition silently stopped consuming after the drain timeout.

{{< /changelog-card >}}

#### Coming next

{{< changelog-card >}}

##### **Collect Kubernetes Events**

In a future release, you'll be able to send Kubernetes scheduling events and cluster warnings through the same pipelines as your application logs. The new `kubernetes_events` source watches the Events API, with filtering and deduplication to control what reaches your pipeline.

Thanks to [@elohmeier](https://github.com/elohmeier) for [#24448](https://github.com/vectordotdev/vector/pull/24448), addressing a longstanding [community request](https://github.com/vectordotdev/vector/issues/1293). Available in the next release, `0.65.0`.

{{< /changelog-card >}}

### Transforms and enrichment

{{< changelog-card >}}

#### Adjust metric values with the remap transform

You can now convert a gauge's units, adjust a counter's value, or replace a distribution's samples inside a `remap` transform. You can also read metric values in `filter` and `route` conditions to decide where a metric should go.

[Metric read access](https://github.com/vectordotdev/vector/pull/27264), [counter and gauge writes](https://github.com/vectordotdev/vector/pull/27319), and [distribution sample writes](https://github.com/vectordotdev/vector/pull/27320) bring those operations into VRL. You can also [switch between counter and gauge types](https://github.com/vectordotdev/vector/pull/27080). Histogram, summary, set, and sketch values are available for reading; their value fields remain read-only.

This is a substantial step toward the community's longstanding [metric manipulation request](https://github.com/vectordotdev/vector/issues/5521), which remains open.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Aggregate metrics by when they happened

You can now keep metric samples from different time windows separate even when they arrive together. Enable `event_time` on the `aggregate` transform to group samples by their timestamps. This helps when a destination overwrites values that share a metric series and timestamp.

[Event-time aggregation](https://github.com/vectordotdev/vector/pull/24421) adds controls for out-of-order arrivals. A later [late-event policy](https://github.com/vectordotdev/vector/pull/27045) lets you forward selected incremental metric types unchanged after their bucket's cutoff, rather than dropping them.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Keep lookup data warm across reloads

You can now reload a configuration while keeping the data in your `memory` enrichment tables. A new [`reload_behavior` option](https://github.com/vectordotdev/vector/pull/25547) lets tables preserve their state across reloads.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Spend fewer resources on busy transforms

Configurations with many or large VRL programs now [load and reload faster](https://github.com/vectordotdev/vector/pull/27200), and concurrent transforms [reuse their definitions across batches](https://github.com/vectordotdev/vector/pull/27300). For high-cardinality metrics, [`mode: exact_fingerprint`](https://github.com/vectordotdev/vector/pull/25640) can reduce the memory used to track tag values, with some extra hashing cost and a small risk of collisions.

{{< /changelog-card >}}

### Sinks

{{< changelog-card >}}

#### Send your logs and metrics to OTLP/gRPC collectors

You can now send logs from sources such as `file` and `kafka` to an OTLP/gRPC collector, along with native Vector metrics. Vector handles the conversion to OTLP, so you can connect your existing pipeline to more OpenTelemetry destinations.

Native [log conversion](https://github.com/vectordotdev/vector/pull/26605), [metric conversion](https://github.com/vectordotdev/vector/pull/25738), and the sink's new [gRPC transport](https://github.com/vectordotdev/vector/pull/24972) make this possible. The transport supports TLS, compression, batching, and retries. For trace export, continue to use OTLP/HTTP.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Connect to OpenSearch

<div class="overflow-x-auto">

| Sink | What you can do | Author | PR |
| --- | --- | --- | --- |
| [`opensearch`]({{< ref "/docs/reference/configuration/sinks/opensearch" >}}) | Send data to self-managed OpenSearch, Amazon OpenSearch Service, or OpenSearch Serverless with compatible defaults | [@pront](https://github.com/pront) | [#26722](https://github.com/vectordotdev/vector/pull/26722) |

</div>

The dedicated OpenSearch sink addresses a popular [community request](https://github.com/vectordotdev/vector/issues/11738). Existing OpenSearch configurations can switch from `type: elasticsearch` to `type: opensearch`; Vector selects a compatible bulk API version automatically.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Use federated identities to reach GCP

You can now authenticate GCP components from outside Google Cloud using short-lived federated tokens. [Workload Identity Federation support](https://github.com/vectordotdev/vector/pull/27210) lets Vector accept `external_account` credentials, addressing a popular [community request](https://github.com/vectordotdev/vector/issues/16387) for an alternative to long-lived service account keys.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Control how sinks store and deliver data

* **Keep a growing log file in Azure Blob Storage.** [Append Blob support](https://github.com/vectordotdev/vector/pull/25627) lets successive batches extend a stable blob, with time-based naming available for rotation.
* **Route to several downstream Vector instances.** The `vector` sink now supports [multiple endpoints with load balancing and failover strategies](https://github.com/vectordotdev/vector/pull/25662), configured under `routing`.
* **Keep Postgres inserts moving when a row already exists.** Set [`on_conflict: do_nothing`](https://github.com/vectordotdev/vector/pull/26628) to skip rows that violate unique constraints instead of failing the whole batch.
* **Flush the final S3 batch during shutdown.** [#27260](https://github.com/vectordotdev/vector/pull/27260) lets disk-buffered sinks flush partial batches when input ends, addressing recurring reports of long batch timeouts holding up graceful shutdown.

{{< /changelog-card >}}

### Codecs

{{< changelog-card >}}

#### Bring MessagePack data into your pipelines

You can now ingest MessagePack objects and arrays as log events using the `message_pack` decoder. Thanks to [@keuin](https://github.com/keuin) and [@byronwolfman](https://github.com/byronwolfman) for [#27119](https://github.com/vectordotdev/vector/pull/27119).

{{< /changelog-card >}}

{{< changelog-card >}}

#### Decode JSON with less CPU

JSON-heavy pipelines benefit from [direct decoding into Vector's value representation](https://github.com/vectordotdev/vector/pull/27475), which reduced decoding time by roughly **40% in the change's benchmarks**.

{{< /changelog-card >}}

### Operations

{{< changelog-card >}}

#### Find bottlenecks and keep telemetry lean

You can now see how much CPU individual transforms and sinks consume. Set `measure_cpu_usage: true` to emit `component_cpu_usage_ns_total`, then use it to focus tuning on the components doing the most work. Support landed for [transforms](https://github.com/vectordotdev/vector/pull/25317) and [sinks](https://github.com/vectordotdev/vector/pull/27097); work on external library threads, such as librdkafka's threads, is outside the measurement.

Long-running collectors also benefit from a [memory leak fix in internal metrics](https://github.com/vectordotdev/vector/pull/26907), which prevents expired metric state from accumulating as labels change.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Running and upgrading Vector

You can catch more configuration mistakes before deployment: [`vector validate --no-environment`](https://github.com/vectordotdev/vector/pull/26048) checks sink structure, and [configuration-loading warnings](https://github.com/vectordotdev/vector/pull/26849) flag settings that were previously ignored, including misspelled fields.

Upgrades need some attention too:

* **Check configurations that use interpolation.** Vector now [parses configuration before substituting environment variables and secrets](https://github.com/vectordotdev/vector/pull/26475), keeping quotes and newlines in substituted values from changing the configuration's structure. Structural interpolation is removed, and environment-variable interpolation remains opt-in. See the [0.62 upgrade guide]({{< ref "/releases/0.62.0/#upgrade-guide" >}}).
* **Update your package repository signing key.** The APT and YUM key changed on December 8. Follow the [migration instructions](/deprecations/#package-repository-signing-key) before your next package update if you have not migrated yet.

For the complete list of changes and upgrade steps, see the [release notes]({{< ref "/releases" >}}).

{{< /changelog-card >}}

### VRL

{{< changelog-card >}}

#### New functions

<div class="overflow-x-auto">

| Function | What you can do | Author | PR |
| --- | --- | --- | --- |
| [`event_type`]({{< ref "/docs/reference/vrl/functions/#event_type" >}}), [`is_log`]({{< ref "/docs/reference/vrl/functions/#is_log" >}}), [`is_metric`]({{< ref "/docs/reference/vrl/functions/#is_metric" >}}), [`is_trace`]({{< ref "/docs/reference/vrl/functions/#is_trace" >}}) | Choose how to process an event based on its type | [@JinchengCao](https://github.com/JinchengCao) | [vector#27521](https://github.com/vectordotdev/vector/pull/27521) |
| [`log10`]({{< ref "/docs/reference/vrl/functions/#log10" >}}), [`pow`]({{< ref "/docs/reference/vrl/functions/#pow" >}}) | Convert between logarithmic and linear scales, such as dBm and milliwatts | [@lchabert](https://github.com/lchabert) | [vrl#2012](https://github.com/vectordotdev/vrl/pull/2012) |
| [`parse_ddtags`]({{< ref "/docs/reference/vrl/functions/#parse_ddtags" >}}) | Turn a Datadog tag string into an object | [@Mk555](https://github.com/Mk555) | [vrl#2084](https://github.com/vectordotdev/vrl/pull/2084) |
| [`range`]({{< ref "/docs/reference/vrl/functions/#range" >}}) | Generate an array of integers from a range | [@lchabert](https://github.com/lchabert) | [vrl#1994](https://github.com/vectordotdev/vrl/pull/1994) |

</div>

{{< /changelog-card >}}

{{< changelog-card >}}

#### Handle more varied input

* **Accept several timestamp formats in one call.** [`parse_timestamp`](https://github.com/vectordotdev/vrl/pull/2036) now tries an array of formats and returns the first match.
* **Read more vendor log formats.** [`parse_cef` with `strict: false`](https://github.com/vectordotdev/vrl/pull/1821) handles some non-compliant CEF output, and [`parse_aws_vpc_flow_log`](https://github.com/vectordotdev/vrl/pull/1879) recognizes fields through version 11.
* **Stop a search once you have a match.** [`break` in `for_each` closures](https://github.com/vectordotdev/vrl/pull/1931) lets you exit a loop early.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Try transformations in the browser

You can now get function completion, signature help, and hover documentation while editing in the [VRL Playground](https://playground.vrl.dev). [Editor assistance](https://github.com/vectordotdev/vector/pull/26545), [runnable examples, and a returned-value view](https://github.com/vectordotdev/vector/pull/26708) make it easier to explore a function and see what an expression produces.

{{< /changelog-card >}}

## Thank you

Thanks to everyone involved in any way: those who contributed code, reviewed PRs, improved the documentation, helped investigate bugs, and, last but not least, shared their use cases. Your input helps shape what Vector can do.

## Appendix

### Vector releases in this window

* [`0.57.0`]({{< ref "/releases/0.57.0" >}}) — 2026-07-14
* [`0.58.0`]({{< ref "/releases/0.58.0" >}}) — 2026-08-26
* [`0.59.0`]({{< ref "/releases/0.59.0" >}}) — 2026-10-06
* [`0.60.0`]({{< ref "/releases/0.60.0" >}}) — 2026-10-19
* [`0.61.0`]({{< ref "/releases/0.61.0" >}}) — 2026-10-29
* [`0.62.0`]({{< ref "/releases/0.62.0" >}}) — 2026-11-16
* [`0.63.0`]({{< ref "/releases/0.63.0" >}}) — 2026-11-30
* [`0.64.0`]({{< ref "/releases/0.64.0" >}}) — 2026-12-14

### VRL

* [VRL CHANGELOG](https://github.com/vectordotdev/vrl/blob/main/CHANGELOG.md)
* [VRL function reference]({{< ref "/docs/reference/vrl/functions" >}})
* [VRL Playground](https://playground.vrl.dev)
