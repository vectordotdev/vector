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

It's been a busy few months since our [July highlights]({{< ref "/blog/highlights-july-2026" >}}). Here are some updates worth highlighting.

## Features

### Sources

{{< changelog-card >}}

#### Scrape Kubernetes workloads as they come and go

You can now scrape metrics from annotated Kubernetes Pods as they are created and removed. The `prometheus_scrape` source uses [Kubernetes Pod discovery](https://github.com/vectordotdev/vector/pull/26013) <small class="author-credit">([@LeeTeng2001](https://github.com/LeeTeng2001), [@pront](https://github.com/pront), [@JinchengCao](https://github.com/JinchengCao))</small> to find targets through the Kubernetes API, follow their scrape annotations, and add Pod metadata to the metrics.

This addresses a longstanding [community request for automatic discovery](https://github.com/vectordotdev/vector/issues/2303). Pods are the first supported discovery role. You can limit discovery by namespace or label selector and combine discovered Pods with static targets.

{{< /changelog-card >}}

#### Coming next

{{< changelog-card >}}

##### **Collect Kubernetes Events**

In a future release, you'll be able to send Kubernetes scheduling events and cluster warnings through the same pipelines as your application logs. The new [`kubernetes_events` source](https://github.com/vectordotdev/vector/pull/24448) <small class="author-credit">([@elohmeier](https://github.com/elohmeier), [@maycmlee](https://github.com/maycmlee), [@pront](https://github.com/pront), [@thomasqueirozb](https://github.com/thomasqueirozb))</small> watches the Events API, with filtering and deduplication to control what reaches your pipeline.

This addresses a longstanding [community request](https://github.com/vectordotdev/vector/issues/1293). Available in the next release, `0.65.0`.

{{< /changelog-card >}}

### Transforms and enrichment

{{< changelog-card >}}

#### Adjust metric values with the remap transform

You can now change metric values inside a `remap` transform and read them when deciding which metrics to keep or where to send them.

* Use [metric read access](https://github.com/vectordotdev/vector/pull/27264) <small class="author-credit">([@JinchengCao](https://github.com/JinchengCao), [@pront](https://github.com/pront), [@OliviaShoup](https://github.com/OliviaShoup))</small> in `remap`, `filter`, and `route`. Histogram, summary, set, and sketch value fields remain read-only.
* Convert a gauge's units or adjust a counter's value with [counter and gauge writes](https://github.com/vectordotdev/vector/pull/27319) <small class="author-credit">([@JinchengCao](https://github.com/JinchengCao))</small>.
* Replace a distribution's samples with [distribution sample writes](https://github.com/vectordotdev/vector/pull/27320) <small class="author-credit">([@JinchengCao](https://github.com/JinchengCao), [@thomasqueirozb](https://github.com/thomasqueirozb))</small>.
* Use `remap` to [switch between counter and gauge types](https://github.com/vectordotdev/vector/pull/27080) <small class="author-credit">([@sghall](https://github.com/sghall))</small>.

This is a substantial step toward the community's longstanding [metric manipulation request](https://github.com/vectordotdev/vector/issues/5521), which remains open.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Aggregate metrics by when they happened

You can now keep metric samples from different time windows separate even when they arrive together. Enable [`event_time`](https://github.com/vectordotdev/vector/pull/24421) <small class="author-credit">([@kaarolch](https://github.com/kaarolch))</small> on the `aggregate` transform to group samples by their timestamps and control how out-of-order arrivals are handled. This helps when a destination overwrites values that share a metric series and timestamp.

Use the [late-event policy](https://github.com/vectordotdev/vector/pull/27045) <small class="author-credit">([@dd-sebastien-lb](https://github.com/dd-sebastien-lb))</small> to forward selected incremental metric types unchanged after their bucket's cutoff.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Keep lookup data warm across reloads

You can now reload a configuration while keeping the data in your `memory` enrichment tables. A new [`reload_behavior` option](https://github.com/vectordotdev/vector/pull/25547) <small class="author-credit">([@esensar](https://github.com/esensar), [@pront](https://github.com/pront))</small> lets tables preserve their state across reloads.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Spend fewer resources on busy transforms

Pipelines with large `remap` programs can process more events per second in `0.63` because Vector [shares the compiled program across concurrent batches](https://github.com/vectordotdev/vector/pull/27300) <small class="author-credit">([@pront](https://github.com/pront), [@madob3](https://github.com/madob3))</small>. In an end-to-end benchmark where each event ran only a small part of a large VRL program, throughput reached **3.1×** the previous rate at the default chunk size of 1,000 events and **about 33×** with the chunk size set to eight.

* Configurations with many or large VRL programs also load and reload faster because Vector can [list output ports without compiling each program](https://github.com/vectordotdev/vector/pull/27200) <small class="author-credit">([@ccdd4ever](https://github.com/ccdd4ever))</small>.
* For high-cardinality metrics, [`mode: exact_fingerprint`](https://github.com/vectordotdev/vector/pull/25640) <small class="author-credit">([@ArunPiduguDD](https://github.com/ArunPiduguDD), [@pront](https://github.com/pront))</small> can reduce the memory needed to track tag values, with some extra hashing cost and a small risk of collisions.

{{< /changelog-card >}}

### Sinks

{{< changelog-card >}}

#### Major new OpenTelemetry features

You can now send native Vector metrics such as counters and gauges to OpenTelemetry collectors with the [OTLP serializer](https://github.com/vectordotdev/vector/pull/25738) <small class="author-credit">([@petere-datadog](https://github.com/petere-datadog), [@pront](https://github.com/pront))</small>.

* Export logs from sources such as `file` and `kafka` with [native log conversion](https://github.com/vectordotdev/vector/pull/26605) <small class="author-credit">([@thomasqueirozb](https://github.com/thomasqueirozb), [@pront](https://github.com/pront), [@OliviaShoup](https://github.com/OliviaShoup))</small>.
* Use the sink's [gRPC transport](https://github.com/vectordotdev/vector/pull/24972) <small class="author-credit">([@thomasqueirozb](https://github.com/thomasqueirozb), [@sakateka](https://github.com/sakateka), [@pront](https://github.com/pront))</small> for TLS, compression, batching, and retries.

For trace export, continue to use OTLP/HTTP.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Connect to OpenSearch

<div class="overflow-x-auto">

| Sink | What you can do | Author | PR |
| --- | --- | --- | --- |
| [`opensearch`]({{< ref "/docs/reference/configuration/sinks/opensearch" >}}) | Send data to self-managed OpenSearch, Amazon OpenSearch Service, or OpenSearch Serverless with compatible defaults | [@pront](https://github.com/pront) | [#26722](https://github.com/vectordotdev/vector/pull/26722) |

</div>

OpenSearch is now officially supported in Vector, addressing a popular [community request](https://github.com/vectordotdev/vector/issues/11738).

{{< /changelog-card >}}

{{< changelog-card >}}

#### Use federated identities to reach GCP

You can now authenticate GCP components from outside Google Cloud using short-lived federated tokens. With [Workload Identity Federation support](https://github.com/vectordotdev/vector/pull/27210) <small class="author-credit">([@jpatra72](https://github.com/jpatra72))</small>, Vector accepts `external_account` credentials. This addresses a popular [community request](https://github.com/vectordotdev/vector/issues/16387) for an alternative to long-lived service account keys.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Control how sinks store and deliver data

* **Keep a growing log file in Azure Blob Storage.** Use [Append Blob support](https://github.com/vectordotdev/vector/pull/25627) <small class="author-credit">([@Danielku15](https://github.com/Danielku15))</small> to extend a stable blob across successive batches, with time-based naming available for rotation.
* **Route to several downstream Vector instances.** The `vector` sink now supports [multiple endpoints with load balancing and failover strategies](https://github.com/vectordotdev/vector/pull/25662) <small class="author-credit">([@fpytloun](https://github.com/fpytloun))</small>, configured under `routing`.
* **Keep Postgres inserts moving when a row already exists.** Set [`on_conflict: do_nothing`](https://github.com/vectordotdev/vector/pull/26628) <small class="author-credit">([@vaughnw128](https://github.com/vaughnw128))</small> to skip rows that violate unique constraints instead of failing the whole batch.

{{< /changelog-card >}}

### Codecs

{{< changelog-card >}}

#### Bring MessagePack data into your pipelines

You can now ingest MessagePack objects and arrays as log events using the [`message_pack` decoder](https://github.com/vectordotdev/vector/pull/27119) <small class="author-credit">([@byronwolfman](https://github.com/byronwolfman), [@keuin](https://github.com/keuin))</small>.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Decode JSON with less CPU

JSON-heavy pipelines benefit from [direct decoding into Vector's value representation](https://github.com/vectordotdev/vector/pull/27475) <small class="author-credit">([@Yubinghan1](https://github.com/Yubinghan1))</small>, which reduced decoding time by roughly **40% in the change's benchmarks**.

{{< /changelog-card >}}

### Operations

{{< changelog-card >}}

#### Keep disk-buffered pipelines moving

* When you reload a pipeline in `0.64`, Vector can [reuse a disk buffer that an idle transform used to keep locked](https://github.com/vectordotdev/vector/pull/27435) <small class="author-credit">([@bruceg](https://github.com/bruceg))</small>.
* Readers can [pick up new records as soon as the write completes](https://github.com/vectordotdev/vector/pull/27436) <small class="author-credit">([@bruceg](https://github.com/bruceg))</small>.
* Sinks such as `aws_s3` [flush the final partial batch](https://github.com/vectordotdev/vector/pull/27260) <small class="author-credit">([@garryliu-stripe](https://github.com/garryliu-stripe), [@pront](https://github.com/pront))</small> when buffered input ends during graceful shutdown.
* Use [disk buffer lifecycle logs and metrics](https://github.com/vectordotdev/vector/pull/26050) <small class="author-credit">([@Jansen-w](https://github.com/Jansen-w))</small> to see when a reload leaves a disk buffer behind.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Find CPU-heavy components

You can now see how much CPU individual [transforms](https://github.com/vectordotdev/vector/pull/25317) and [sinks](https://github.com/vectordotdev/vector/pull/27097) <small class="author-credit">([@gwenaskell](https://github.com/gwenaskell))</small> consume. Set `measure_cpu_usage: true` to emit `component_cpu_usage_ns_total`, then use it to focus tuning on the components doing the most work. Work on external library threads, such as librdkafka's threads, falls outside the measurement.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Running and upgrading Vector

##### **Before deploying**

* Check sink structure with [`vector validate --no-environment`](https://github.com/vectordotdev/vector/pull/26048) <small class="author-credit">([@thomasqueirozb](https://github.com/thomasqueirozb))</small>.
* Review [configuration-loading warnings](https://github.com/vectordotdev/vector/pull/26849) <small class="author-credit">([@pront](https://github.com/pront))</small> for previously ignored settings, including misspelled fields.

##### **Before upgrading**

* **Review configurations that use interpolation.** Starting in `0.62`, Vector [parses configuration before substituting environment variables and secrets](https://github.com/vectordotdev/vector/pull/26475), so quotes and newlines in values stay within their fields. The [0.62 upgrade guide]({{< ref "/releases/0.62.0/#upgrade-guide" >}}) explains the removal of structural interpolation and how to opt in to environment-variable interpolation.
* **Update your APT or YUM repository signing key.** The key changed on December 8. If you haven't migrated, follow the [migration instructions](/deprecations/#package-repository-signing-key) before your next package update.

See the [release notes]({{< ref "/releases" >}}) for all changes and upgrade steps.

{{< /changelog-card >}}

### VRL

{{< changelog-card >}}

#### New functions

<div class="overflow-x-auto">

| Function | What you can do | Author | PR |
| --- | --- | --- | --- |
| [`event_type`]({{< ref "/docs/reference/vrl/functions/#event_type" >}}), [`is_log`]({{< ref "/docs/reference/vrl/functions/#is_log" >}}), [`is_metric`]({{< ref "/docs/reference/vrl/functions/#is_metric" >}}), [`is_trace`]({{< ref "/docs/reference/vrl/functions/#is_trace" >}}) | Choose how to process an event based on its type | [@JinchengCao](https://github.com/JinchengCao), [@pront](https://github.com/pront) | [vector#27521](https://github.com/vectordotdev/vector/pull/27521) |
| [`log10`]({{< ref "/docs/reference/vrl/functions/#log10" >}}), [`pow`]({{< ref "/docs/reference/vrl/functions/#pow" >}}) | Convert between logarithmic and linear scales, such as dBm and milliwatts | [@lchabert](https://github.com/lchabert), [@pront](https://github.com/pront) | [vrl#2012](https://github.com/vectordotdev/vrl/pull/2012) |
| [`parse_ddtags`]({{< ref "/docs/reference/vrl/functions/#parse_ddtags" >}}) | Turn a Datadog tag string into an object | [@Mk555](https://github.com/Mk555) | [vrl#2084](https://github.com/vectordotdev/vrl/pull/2084) |
| [`range`]({{< ref "/docs/reference/vrl/functions/#range" >}}) | Generate an array of integers from a range | [@lchabert](https://github.com/lchabert), [@pront](https://github.com/pront) | [vrl#1994](https://github.com/vectordotdev/vrl/pull/1994) |

</div>

{{< /changelog-card >}}

{{< changelog-card >}}

#### Handle more varied input

* Pass an array of formats to [`parse_timestamp`](https://github.com/vectordotdev/vrl/pull/2036) <small class="author-credit">([@sainad2222](https://github.com/sainad2222))</small> to get the first match.
* Read some non-compliant CEF output with [`parse_cef` and `strict: false`](https://github.com/vectordotdev/vrl/pull/1821) <small class="author-credit">([@jacklongsd](https://github.com/jacklongsd), [@thomasqueirozb](https://github.com/thomasqueirozb))</small>.
* Read VPC flow log fields through version 11 with [`parse_aws_vpc_flow_log`](https://github.com/vectordotdev/vrl/pull/1879) <small class="author-credit">([@avestuk](https://github.com/avestuk))</small>.
* Stop a search early with [`break` in `for_each` closures](https://github.com/vectordotdev/vrl/pull/1931) <small class="author-credit">([@jimmystewpot](https://github.com/jimmystewpot))</small>.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Try transformations in the browser

The [VRL Playground](https://playground.vrl.dev) makes it easier to write and try expressions in your browser.

* Get function completion, signature help, and hover documentation with [editor assistance](https://github.com/vectordotdev/vector/pull/26545) <small class="author-credit">([@MathieuSlt](https://github.com/MathieuSlt), [@pront](https://github.com/pront))</small>.
* Use [runnable examples and a returned-value view](https://github.com/vectordotdev/vector/pull/26708) <small class="author-credit">([@pront](https://github.com/pront))</small> to see what an expression produces.

{{< /changelog-card >}}

## Thank you

We encourage everyone in the Vector community to [share ideas](https://github.com/vectordotdev/vector/discussions), request new features and never hesitate to [open a bug report](https://github.com/vectordotdev/vector/issues/new). Every detail helps, especially a quick note about what you're trying to do with Vector.

Again, big thanks to everyone who helped make Vector better.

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
