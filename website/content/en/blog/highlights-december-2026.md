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

You can now scrape metrics from annotated Kubernetes Pods as they are created and removed. The `prometheus_scrape` source uses [Kubernetes Pod discovery](https://github.com/vectordotdev/vector/pull/26013) to find targets through the Kubernetes API, follow their scrape annotations, and add Pod metadata to the metrics.

This addresses a longstanding [community request for automatic discovery](https://github.com/vectordotdev/vector/issues/2303). Pods are the first supported discovery role. You can limit discovery by namespace or label selector and combine discovered Pods with static targets.

{{< /changelog-card >}}

#### Coming next

{{< changelog-card >}}

##### **Collect Kubernetes Events**

In a future release, you'll be able to send Kubernetes scheduling events and cluster warnings through the same pipelines as your application logs. The new [`kubernetes_events` source](https://github.com/vectordotdev/vector/pull/24448) watches the Events API, with filtering and deduplication to control what reaches your pipeline.

This addresses a longstanding [community request](https://github.com/vectordotdev/vector/issues/1293). Available in the next release, `0.65.0`.

{{< /changelog-card >}}

### Transforms and enrichment

{{< changelog-card >}}

#### Adjust metric values with the remap transform

You can now change metric values inside a `remap` transform and read them when deciding which metrics to keep or where to send them.

* Use [metric read access](https://github.com/vectordotdev/vector/pull/27264) in `remap`, `filter`, and `route`. Histogram, summary, set, and sketch value fields remain read-only.
* Convert a gauge's units or adjust a counter's value with [counter and gauge writes](https://github.com/vectordotdev/vector/pull/27319).
* Replace a distribution's samples with [distribution sample writes](https://github.com/vectordotdev/vector/pull/27320).
* Use `remap` to [switch between counter and gauge types](https://github.com/vectordotdev/vector/pull/27080).

This is a substantial step toward the community's longstanding [metric manipulation request](https://github.com/vectordotdev/vector/issues/5521), which remains open.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Aggregate metrics by when they happened

You can now keep metric samples from different time windows separate even when they arrive together. Enable [`event_time`](https://github.com/vectordotdev/vector/pull/24421) on the `aggregate` transform to group samples by their timestamps and control how out-of-order arrivals are handled. This helps when a destination overwrites values that share a metric series and timestamp.

Use the [late-event policy](https://github.com/vectordotdev/vector/pull/27045) to forward selected incremental metric types unchanged after their bucket's cutoff.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Keep lookup data warm across reloads

You can now reload a configuration while keeping the data in your `memory` enrichment tables. A new [`reload_behavior` option](https://github.com/vectordotdev/vector/pull/25547) lets tables preserve their state across reloads.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Spend fewer resources on busy transforms

Pipelines with large `remap` programs can process more events per second in `0.63` because Vector [shares the compiled program across concurrent batches](https://github.com/vectordotdev/vector/pull/27300). In an end-to-end benchmark where each event ran only a small part of a large VRL program, throughput reached **3.1×** the previous rate at the default chunk size of 1,000 events and **about 33×** with the chunk size set to eight.

* Configurations with many or large VRL programs also load and reload faster because Vector can [list output ports without compiling each program](https://github.com/vectordotdev/vector/pull/27200).
* For high-cardinality metrics, [`mode: exact_fingerprint`](https://github.com/vectordotdev/vector/pull/25640) can reduce the memory needed to track tag values, with some extra hashing cost and a small risk of collisions.

{{< /changelog-card >}}

### Sinks

{{< changelog-card >}}

#### Major new OpenTelemetry features

You can now send native Vector metrics such as counters and gauges to OpenTelemetry collectors with the [OTLP serializer](https://github.com/vectordotdev/vector/pull/25738).

* Export logs from sources such as `file` and `kafka` with [native log conversion](https://github.com/vectordotdev/vector/pull/26605).
* Use the sink's [gRPC transport](https://github.com/vectordotdev/vector/pull/24972) for TLS, compression, batching, and retries.

For trace export, continue to use OTLP/HTTP.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Connect to OpenSearch

<div class="overflow-x-auto">

| Sink | What you can do | PR |
| --- | --- | --- |
| [`opensearch`]({{< ref "/docs/reference/configuration/sinks/opensearch" >}}) | Send data to self-managed OpenSearch, Amazon OpenSearch Service, or OpenSearch Serverless with compatible defaults | [#26722](https://github.com/vectordotdev/vector/pull/26722) |

</div>

OpenSearch is now officially supported in Vector, addressing a popular [community request](https://github.com/vectordotdev/vector/issues/11738).

{{< /changelog-card >}}

{{< changelog-card >}}

#### Use federated identities to reach GCP

You can now authenticate GCP components from outside Google Cloud using short-lived federated tokens. With [Workload Identity Federation support](https://github.com/vectordotdev/vector/pull/27210), Vector accepts `external_account` credentials. This addresses a popular [community request](https://github.com/vectordotdev/vector/issues/16387) for an alternative to long-lived service account keys.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Control how sinks store and deliver data

* **Keep a growing log file in Azure Blob Storage.** Use [Append Blob support](https://github.com/vectordotdev/vector/pull/25627) to extend a stable blob across successive batches, with time-based naming available for rotation.
* **Route to several downstream Vector instances.** The `vector` sink now supports [multiple endpoints with load balancing and failover strategies](https://github.com/vectordotdev/vector/pull/25662), configured under `routing`.
* **Keep Postgres inserts moving when a row already exists.** Set [`on_conflict: do_nothing`](https://github.com/vectordotdev/vector/pull/26628) to skip rows that violate unique constraints instead of failing the whole batch.

{{< /changelog-card >}}

### Codecs

{{< changelog-card >}}

#### Bring MessagePack data into your pipelines

You can now ingest MessagePack objects and arrays as log events using the [`message_pack` decoder](https://github.com/vectordotdev/vector/pull/27119).

{{< /changelog-card >}}

{{< changelog-card >}}

#### Decode JSON with less CPU

JSON-heavy pipelines benefit from [direct decoding into Vector's value representation](https://github.com/vectordotdev/vector/pull/27475), which reduced decoding time by roughly **40% in the change's benchmarks**.

{{< /changelog-card >}}

### Operations

{{< changelog-card >}}

#### Keep disk-buffered pipelines moving

* When you reload a pipeline in `0.64`, Vector can [reuse a disk buffer that an idle transform used to keep locked](https://github.com/vectordotdev/vector/pull/27435).
* Readers can [pick up new records as soon as the write completes](https://github.com/vectordotdev/vector/pull/27436).
* Sinks such as `aws_s3` [flush the final partial batch](https://github.com/vectordotdev/vector/pull/27260) when buffered input ends during graceful shutdown.
* Use [disk buffer lifecycle logs and metrics](https://github.com/vectordotdev/vector/pull/26050) to see when a reload leaves a disk buffer behind.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Find CPU-heavy components

You can now see how much CPU individual [transforms](https://github.com/vectordotdev/vector/pull/25317) and [sinks](https://github.com/vectordotdev/vector/pull/27097) consume. Set `measure_cpu_usage: true` to emit `component_cpu_usage_ns_total`, then use it to focus tuning on the components doing the most work. Work on external library threads, such as librdkafka's threads, falls outside the measurement.

{{< /changelog-card >}}

{{< changelog-card >}}

#### Running and upgrading Vector

##### **Before deploying**

* Check sink structure with [`vector validate --no-environment`](https://github.com/vectordotdev/vector/pull/26048).
* Review [configuration-loading warnings](https://github.com/vectordotdev/vector/pull/26849) for previously ignored settings, including misspelled fields.

##### **Before upgrading**

* **Review configurations that use interpolation.** Starting in `0.62`, Vector [parses configuration before substituting environment variables and secrets](https://github.com/vectordotdev/vector/pull/26475), so quotes and newlines in values stay within their fields. The [0.62 upgrade guide]({{< ref "/releases/0.62.0/#upgrade-guide" >}}) explains the removal of structural interpolation and how to opt in to environment-variable interpolation.
* **Update your APT or YUM repository signing key.** The key changed on December 8. If you haven't migrated, follow the [migration instructions](/deprecations/#package-repository-signing-key) before your next package update.

See the [release notes]({{< ref "/releases" >}}) for all changes and upgrade steps.

{{< /changelog-card >}}

### VRL

{{< changelog-card >}}

#### New functions

<div class="overflow-x-auto">

| Function | What you can do | PR |
| --- | --- | --- |
| [`event_type`]({{< ref "/docs/reference/vrl/functions/#event_type" >}}), [`is_log`]({{< ref "/docs/reference/vrl/functions/#is_log" >}}), [`is_metric`]({{< ref "/docs/reference/vrl/functions/#is_metric" >}}), [`is_trace`]({{< ref "/docs/reference/vrl/functions/#is_trace" >}}) | Choose how to process an event based on its type | [vector#27521](https://github.com/vectordotdev/vector/pull/27521) |
| [`log10`]({{< ref "/docs/reference/vrl/functions/#log10" >}}), [`pow`]({{< ref "/docs/reference/vrl/functions/#pow" >}}) | Convert between logarithmic and linear scales, such as dBm and milliwatts | [vrl#2012](https://github.com/vectordotdev/vrl/pull/2012) |
| [`parse_ddtags`]({{< ref "/docs/reference/vrl/functions/#parse_ddtags" >}}) | Turn a Datadog tag string into an object | [vrl#2084](https://github.com/vectordotdev/vrl/pull/2084) |
| [`range`]({{< ref "/docs/reference/vrl/functions/#range" >}}) | Generate an array of integers from a range | [vrl#1994](https://github.com/vectordotdev/vrl/pull/1994) |

</div>

{{< /changelog-card >}}

{{< changelog-card >}}

#### Handle more varied input

* Pass an array of formats to [`parse_timestamp`](https://github.com/vectordotdev/vrl/pull/2036) to get the first match.
* Read some non-compliant CEF output with [`parse_cef` and `strict: false`](https://github.com/vectordotdev/vrl/pull/1821).
* Read VPC flow log fields through version 11 with [`parse_aws_vpc_flow_log`](https://github.com/vectordotdev/vrl/pull/1879).
* Stop a search early with [`break` in `for_each` closures](https://github.com/vectordotdev/vrl/pull/1931).

{{< /changelog-card >}}

{{< changelog-card >}}

#### Try transformations in the browser

The [VRL Playground](https://playground.vrl.dev) makes it easier to write and try expressions in your browser.

* Get function completion, signature help, and hover documentation with [editor assistance](https://github.com/vectordotdev/vector/pull/26545).
* Use [runnable examples and a returned-value view](https://github.com/vectordotdev/vector/pull/26708) to see what an expression produces.

{{< /changelog-card >}}

## Thank you

We encourage everyone in the Vector community to [share ideas](https://github.com/vectordotdev/vector/discussions), request new features and never hesitate to [open a bug report](https://github.com/vectordotdev/vector/issues/new). Every detail helps, especially a quick note about what you're trying to do with Vector.

Again, big thanks to everyone who helped make Vector better.

<figure id="contributors" class="contributor-cloud">
  <figcaption>Vector and VRL PR contributors for this roundup</figcaption>
  <ul role="list">
    <li><a href="https://github.com/20agbekodo">@20agbekodo</a></li>
    <li data-size="medium"><a href="https://github.com/abbit">@abbit</a></li>
    <li><a href="https://github.com/AdwaitKulkarni58">@AdwaitKulkarni58</a></li>
    <li><a href="https://github.com/akashvbabu91">@akashvbabu91</a></li>
    <li><a href="https://github.com/Alex-Souslik">@Alex-Souslik</a></li>
    <li data-size="large"><a href="https://github.com/anpawo">@anpawo</a></li>
    <li data-size="medium"><a href="https://github.com/antoninferrand">@antoninferrand</a></li>
    <li><a href="https://github.com/apatruddog">@apatruddog</a></li>
    <li data-size="largest"><a href="https://github.com/arfa79">@arfa79</a></li>
    <li data-size="large"><a href="https://github.com/armleth">@armleth</a></li>
    <li><a href="https://github.com/Arpafaucon">@Arpafaucon</a></li>
    <li><a href="https://github.com/artusmode">@artusmode</a></li>
    <li data-size="large"><a href="https://github.com/ArunPiduguDD">@ArunPiduguDD</a></li>
    <li><a href="https://github.com/astorath">@astorath</a></li>
    <li><a href="https://github.com/avestuk">@avestuk</a></li>
    <li><a href="https://github.com/AxisNow-Dev">@AxisNow-Dev</a></li>
    <li><a href="https://github.com/AyseGokmen">@AyseGokmen</a></li>
    <li><a href="https://github.com/benjamin-awd">@benjamin-awd</a></li>
    <li><a href="https://github.com/blackmore-technology-group">@blackmore-technology-group</a></li>
    <li><a href="https://github.com/bpceee">@bpceee</a></li>
    <li data-size="largest"><a href="https://github.com/bruceg">@bruceg</a></li>
    <li><a href="https://github.com/byronwolfman">@byronwolfman</a></li>
    <li><a href="https://github.com/cahartma">@cahartma</a></li>
    <li data-size="large"><a href="https://github.com/Captain1653">@Captain1653</a></li>
    <li><a href="https://github.com/ccdd4ever">@ccdd4ever</a></li>
    <li><a href="https://github.com/cjford">@cjford</a></li>
    <li><a href="https://github.com/clementd-dd">@clementd-dd</a></li>
    <li><a href="https://github.com/cmetz100">@cmetz100</a></li>
    <li><a href="https://github.com/connoryy">@connoryy</a></li>
    <li data-size="medium"><a href="https://github.com/Danielku15">@Danielku15</a></li>
    <li data-size="large"><a href="https://github.com/dd-sebastien-lb">@dd-sebastien-lb</a></li>
    <li data-size="medium"><a href="https://github.com/domalessi">@domalessi</a></li>
    <li><a href="https://github.com/dsavov">@dsavov</a></li>
    <li><a href="https://github.com/eldondevat">@eldondevat</a></li>
    <li><a href="https://github.com/elohmeier">@elohmeier</a></li>
    <li><a href="https://github.com/emillen">@emillen</a></li>
    <li><a href="https://github.com/erhudy">@erhudy</a></li>
    <li><a href="https://github.com/EricaJ6">@EricaJ6</a></li>
    <li data-size="large"><a href="https://github.com/esensar">@esensar</a></li>
    <li><a href="https://github.com/estherk15">@estherk15</a></li>
    <li data-size="medium"><a href="https://github.com/evazorro">@evazorro</a></li>
    <li><a href="https://github.com/florissmit10">@florissmit10</a></li>
    <li data-size="medium"><a href="https://github.com/fpytloun">@fpytloun</a></li>
    <li><a href="https://github.com/frank-hivewatch">@frank-hivewatch</a></li>
    <li><a href="https://github.com/frankhorv">@frankhorv</a></li>
    <li><a href="https://github.com/ganelo">@ganelo</a></li>
    <li><a href="https://github.com/garryliu-stripe">@garryliu-stripe</a></li>
    <li><a href="https://github.com/GeorgeHahn">@GeorgeHahn</a></li>
    <li><a href="https://github.com/git-thuerk-done">@git-thuerk-done</a></li>
    <li><a href="https://github.com/Goldloli">@Goldloli</a></li>
    <li data-size="large"><a href="https://github.com/graphcareful">@graphcareful</a></li>
    <li><a href="https://github.com/GreyLilac09">@GreyLilac09</a></li>
    <li data-size="large"><a href="https://github.com/guilload">@guilload</a></li>
    <li data-size="largest"><a href="https://github.com/gwenaskell">@gwenaskell</a></li>
    <li><a href="https://github.com/hjooh">@hjooh</a></li>
    <li><a href="https://github.com/hligit">@hligit</a></li>
    <li><a href="https://github.com/hz2">@hz2</a></li>
    <li><a href="https://github.com/iandelahorne">@iandelahorne</a></li>
    <li data-size="medium"><a href="https://github.com/itang06">@itang06</a></li>
    <li><a href="https://github.com/j-c-fuchs">@j-c-fuchs</a></li>
    <li data-size="medium"><a href="https://github.com/jackie8c">@jackie8c</a></li>
    <li><a href="https://github.com/jacklongsd">@jacklongsd</a></li>
    <li data-size="medium"><a href="https://github.com/JakubOnderka">@JakubOnderka</a></li>
    <li data-size="medium"><a href="https://github.com/janine-c">@janine-c</a></li>
    <li><a href="https://github.com/Jansen-w">@Jansen-w</a></li>
    <li><a href="https://github.com/jh7459-gh">@jh7459-gh</a></li>
    <li data-size="large"><a href="https://github.com/jimmystewpot">@jimmystewpot</a></li>
    <li data-size="largest"><a href="https://github.com/JinchengCao">@JinchengCao</a></li>
    <li><a href="https://github.com/johannesfloriangeiger">@johannesfloriangeiger</a></li>
    <li><a href="https://github.com/jpatra72">@jpatra72</a></li>
    <li data-size="medium"><a href="https://github.com/kaarolch">@kaarolch</a></li>
    <li><a href="https://github.com/keuin">@keuin</a></li>
    <li><a href="https://github.com/kimjune01">@kimjune01</a></li>
    <li><a href="https://github.com/klondikedragon">@klondikedragon</a></li>
    <li data-size="medium"><a href="https://github.com/kobihikri">@kobihikri</a></li>
    <li data-size="medium"><a href="https://github.com/koen-serry">@koen-serry</a></li>
    <li data-size="medium"><a href="https://github.com/LastPatriot">@LastPatriot</a></li>
    <li data-size="medium"><a href="https://github.com/lchabert">@lchabert</a></li>
    <li><a href="https://github.com/LeeTeng2001">@LeeTeng2001</a></li>
    <li data-size="large"><a href="https://github.com/lukesteensen">@lukesteensen</a></li>
    <li data-size="medium"><a href="https://github.com/madob3">@madob3</a></li>
    <li><a href="https://github.com/maklean">@maklean</a></li>
    <li><a href="https://github.com/MathieuSlt">@MathieuSlt</a></li>
    <li data-size="medium"><a href="https://github.com/maycmlee">@maycmlee</a></li>
    <li><a href="https://github.com/meirdev">@meirdev</a></li>
    <li><a href="https://github.com/Mk555">@Mk555</a></li>
    <li><a href="https://github.com/mojish">@mojish</a></li>
    <li><a href="https://github.com/nicholasklem">@nicholasklem</a></li>
    <li data-size="large"><a href="https://github.com/notpeter">@notpeter</a></li>
    <li><a href="https://github.com/oganel">@oganel</a></li>
    <li data-size="medium"><a href="https://github.com/OliviaShoup">@OliviaShoup</a></li>
    <li data-size="medium"><a href="https://github.com/omwbennett">@omwbennett</a></li>
    <li><a href="https://github.com/opencow">@opencow</a></li>
    <li><a href="https://github.com/PatrickRibbsaeter">@PatrickRibbsaeter</a></li>
    <li><a href="https://github.com/patsroka">@patsroka</a></li>
    <li data-size="large"><a href="https://github.com/petere-datadog">@petere-datadog</a></li>
    <li><a href="https://github.com/pos-ei-don">@pos-ei-don</a></li>
    <li data-size="largest"><a href="https://github.com/pront">@pront</a></li>
    <li><a href="https://github.com/quwin">@quwin</a></li>
    <li><a href="https://github.com/ronitanilkumar">@ronitanilkumar</a></li>
    <li data-size="medium"><a href="https://github.com/rtrieu">@rtrieu</a></li>
    <li><a href="https://github.com/sainad2222">@sainad2222</a></li>
    <li><a href="https://github.com/sakateka">@sakateka</a></li>
    <li><a href="https://github.com/sandervandegeijn">@sandervandegeijn</a></li>
    <li><a href="https://github.com/sdavtaker">@sdavtaker</a></li>
    <li><a href="https://github.com/sghall">@sghall</a></li>
    <li><a href="https://github.com/simdugas">@simdugas</a></li>
    <li data-size="medium"><a href="https://github.com/simonhammes">@simonhammes</a></li>
    <li><a href="https://github.com/slopgobblercobbler">@slopgobblercobbler</a></li>
    <li><a href="https://github.com/Socialpranker">@Socialpranker</a></li>
    <li><a href="https://github.com/srstrickland">@srstrickland</a></li>
    <li><a href="https://github.com/StephenWakely">@StephenWakely</a></li>
    <li><a href="https://github.com/steveduan-IDME">@steveduan-IDME</a></li>
    <li><a href="https://github.com/stigglor">@stigglor</a></li>
    <li data-size="medium"><a href="https://github.com/Stunned1">@Stunned1</a></li>
    <li><a href="https://github.com/suryakant-source">@suryakant-source</a></li>
    <li data-size="medium"><a href="https://github.com/taylorchandleryoung">@taylorchandleryoung</a></li>
    <li data-size="medium"><a href="https://github.com/tchanturia">@tchanturia</a></li>
    <li data-size="medium"><a href="https://github.com/teodordelibasic-db">@teodordelibasic-db</a></li>
    <li data-size="largest"><a href="https://github.com/tessneau">@tessneau</a></li>
    <li data-size="largest"><a href="https://github.com/thomasqueirozb">@thomasqueirozb</a></li>
    <li data-size="medium"><a href="https://github.com/titaneric">@titaneric</a></li>
    <li><a href="https://github.com/tstenner">@tstenner</a></li>
    <li><a href="https://github.com/valerypetrov">@valerypetrov</a></li>
    <li><a href="https://github.com/vaughnw128">@vaughnw128</a></li>
    <li><a href="https://github.com/vedjaw">@vedjaw</a></li>
    <li><a href="https://github.com/vibe">@vibe</a></li>
    <li><a href="https://github.com/vinzee">@vinzee</a></li>
    <li data-size="medium"><a href="https://github.com/vladimir-dd">@vladimir-dd</a></li>
    <li data-size="medium"><a href="https://github.com/vparfonov">@vparfonov</a></li>
    <li><a href="https://github.com/xfocus3">@xfocus3</a></li>
    <li><a href="https://github.com/Xuanwo">@Xuanwo</a></li>
    <li data-size="large"><a href="https://github.com/yackushevas">@yackushevas</a></li>
    <li><a href="https://github.com/yorickvanzweeden">@yorickvanzweeden</a></li>
    <li><a href="https://github.com/Yubinghan1">@Yubinghan1</a></li>
    <li><a href="https://github.com/zaugust4891">@zaugust4891</a></li>
  </ul>
</figure>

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
