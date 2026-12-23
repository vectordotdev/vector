---
title: 2026 Retro
short: COSE 2026 retrospective
description: COSE looks back at the contributors and community requests that shaped Vector and VRL in 2026.
authors: ["pront"]
date: "2026-12-23"
badges:
  type: retrospective
  domains: ["dev", "community"]
tags: ["community", "open source", "cose", "contributions"]
---

We’re Datadog’s Community Open Source Engineering (COSE) team and we steward Vector and VRL.
We wrote about how the team got started in our [first-year retrospective]({{< ref "/blog/cose-first-year" >}}).
When you open an issue about a stuck pipeline, ask for an integration, or send a patch, you help shape
what we work on and what ships.
In 2026, more people opened their first PR to Vector or VRL, and several long-standing requests made it into releases.

## The growing Vector and VRL contributor community

We’re happy to see more people open their first PR to either project and more contributors come back.

{{< changelog-card >}}

<figure class="stat-figure not-prose">
  <ul role="list">
    <li>
      <strong class="stat-number">+89%</strong>
      <span>More contributors than in 2025</span>
    </li>
    <li>
      <strong class="stat-number">380</strong>
      <span>Contributors opened a PR</span>
    </li>
    <li>
      <strong class="stat-number">313</strong>
      <span>First-time contributors</span>
    </li>
  </ul>
</figure>

{{< /changelog-card >}}

Of this year’s first-time contributors, **91 opened a second PR**.

<div class="overflow-x-auto">

| Year | PR authors | First-time authors | Returning authors |
| --- | ---: | ---: | ---: |
| 2024 | 187 | 139 | 48 |
| 2025 | 201 | 149 | 52 |
| 2026 | **380** | **313** | **67** |

</div>

## A faster release cadence

We typically shipped a new version every six weeks. Later in the year, we released more often so
you could pick up fixes and new features sooner.

{{< changelog-card >}}

<figure class="stat-figure not-prose">
  <ul role="list">
    <li>
      <strong class="stat-number">12</strong>
      <span>Vector releases in 2026</span>
    </li>
    <li>
      <strong class="stat-number">2,155</strong>
      <span>Merged pull requests in
        <a href="https://github.com/vectordotdev/vector/pulls?q=is%3Apr+is%3Amerged+base%3Amaster+merged%3A2026-01-01..2026-12-22">Vector</a> and
        <a href="https://github.com/vectordotdev/vrl/pulls?q=is%3Apr+is%3Amerged+base%3Amain+merged%3A2026-01-01..2026-12-22">VRL</a>
      </span>
    </li>
  </ul>
</figure>

{{< /changelog-card >}}

## Long-standing requests that shipped

The request for **Parquet in S3** dated back to 2019, and the one for a **dedicated OpenSearch sink**
to 2022.

<div class="overflow-x-auto">

| Request | What shipped |
| --- | --- |
| [Parquet in the S3 sink](https://github.com/vectordotdev/vector/issues/1374) | The S3 sink can [write Parquet batches](https://github.com/vectordotdev/vector/pull/25156) with schema inference or a supplied schema. Official binaries include it from [Vector 0.56]({{< ref "/releases/0.56.0" >}}). |
| [An OpenSearch destination](https://github.com/vectordotdev/vector/issues/11738) | [Vector 0.61]({{< ref "/releases/0.61.0" >}}) added a dedicated [`opensearch` sink]({{< ref "/docs/reference/configuration/sinks/opensearch" >}}) for self-managed OpenSearch, Amazon OpenSearch Service, and Amazon OpenSearch Serverless. |
| [Native Windows Event Log collection](https://github.com/vectordotdev/vector/issues/1206) | The [Windows Event Log source]({{< ref "/docs/reference/configuration/sources/windows_event_log" >}}) can resume from a bookmark after a restart. It shipped in [Vector 0.55]({{< ref "/releases/0.55.0" >}}). |
| [Prometheus endpoint discovery](https://github.com/vectordotdev/vector/issues/2303) | [Vector 0.63]({{< ref "/releases/0.63.0" >}}) lets [`prometheus_scrape`]({{< ref "/docs/reference/configuration/sources/prometheus_scrape" >}}) discover annotated Kubernetes Pods. |
| [Google Cloud Workload Identity Federation](https://github.com/vectordotdev/vector/issues/16387) | Deployments outside GCP can [use short-lived federated credentials](https://github.com/vectordotdev/vector/pull/27210) for services such as Pub/Sub and Cloud Storage in [Vector 0.63]({{< ref "/releases/0.63.0" >}}). |
| [Azure Monitor Logs Ingestion](https://github.com/vectordotdev/vector/issues/20978) | The [`azure_logs_ingestion` sink]({{< ref "/docs/reference/configuration/sinks/azure_logs_ingestion" >}}) added support for Azure Monitor’s Logs Ingestion API and data collection rules in [Vector 0.54]({{< ref "/releases/0.54.0" >}}). |
| [Trace output for Kafka](https://github.com/vectordotdev/vector/issues/18252) | You can [send trace events to Kafka](https://github.com/vectordotdev/vector/pull/24639) with the `kafka` sink as of [Vector 0.55]({{< ref "/releases/0.55.0" >}}). |
| [Native metrics over OTLP](https://github.com/vectordotdev/vector/issues/17310) | The [OTLP serializer](https://github.com/vectordotdev/vector/pull/25738) can encode native Vector counters, gauges, aggregated histograms, and summaries as of [Vector 0.58]({{< ref "/releases/0.58.0" >}}). |
| [Scrolling in `vector top`](https://github.com/vectordotdev/vector/issues/5883) | [Vector 0.54]({{< ref "/releases/0.54.0" >}}) added [keybindings for scrolling, sorting, and filtering](https://github.com/vectordotdev/vector/pull/24355). Press `?` to see the controls. |

</div>

Our [July highlights]({{< ref "/blog/highlights-july-2026" >}}) and
[December highlights]({{< ref "/blog/highlights-december-2026" >}}) cover more of what shipped.

## Development and contributors

If your patch has been waiting a while for a first review, a follow-up comment on the PR is welcome.
We’ve published [how we prioritize reviews and what helps a PR move forward](https://github.com/vectordotdev/vector/blob/master/COMMUNITY_RESPONSE_EXPECTATIONS.md#pull-requests).
Our team grew this year, which should give us more time to work through the queue and give you a clear next step sooner.

## Reliability

We fixed several issues affecting pipelines with disk buffers, including a stall that could leave a
reload or shutdown hanging and a crash recovery bug that could keep a restarted pipeline from
accepting new events.

After a Kafka rebalance, Vector could keep running while lag quietly built up on one partition.
Getting that partition moving again could mean restarting Vector. We [fixed the stall](https://github.com/vectordotdev/vector/pull/26438)
in [Vector 0.64]({{< ref "/releases/0.64.0" >}}), so the source can resume reading the reassigned partition on its own.

## Operations

If your pipeline falls behind, the [latency and buffer metrics we added]({{< ref "/blog/highlights-july-2026" >}}#operations-and-observability)
can help you find where events are piling up. If a transform’s input buffer keeps filling and
[the transform is using little CPU]({{< ref "/blog/highlights-december-2026" >}}#find-cpu-heavy-components),
check whether the downstream sink is keeping up.

## Performance

We documented **13 performance improvements** in
[2026 Vector releases]({{< ref "/releases" >}}). Across different workloads, we shortened
config reloads, raised throughput, and reduced CPU and memory use.

In [Vector 0.63]({{< ref "/releases/0.63.0" >}}), we [started sharing compiled VRL programs across concurrent batches](https://github.com/vectordotdev/vector/pull/27300),
avoiding a copy of the program on every batch. In one end-to-end test where each event ran only a
small part of a large VRL program, throughput reached **3.1× the previous rate** at the default
chunk size.

In one pipeline with about 5,000 remap transforms, a two-file change meant a six-minute reload. A
first-time contributor [traced the wait to an extra VRL compilation step](https://github.com/vectordotdev/vector/pull/27200)
and cut the reload to **about 30 seconds** in their test. We shipped the fix in [Vector 0.63]({{< ref "/releases/0.63.0" >}}).

For Kubernetes logs, we [started reusing counters for each Pod](https://github.com/vectordotdev/vector/pull/26490)
across log lines. In one ingestion test, Vector processed the same logs with **about 14% less peak memory**.

## Keep sharing your feedback

Please keep opening [issues](https://github.com/vectordotdev/vector/issues/new/choose) and starting
[discussions](https://github.com/vectordotdev/vector/discussions). If you’re unsure whether you’ve found a bug,
tell us what happened and what you expected. Keep asking for features you’d like to see. We’ll read what
you share, even if it takes us a while to get to it.

{{< contributor-cloud data="cose-2026-retro" id="vector-contributors" caption="2026 Vector and VRL PR authors" layout="avatars" >}}

## Thank you

As we wrap up 2026, <strong class="text-lg">big thanks</strong> to everyone who uses, builds, or
supports Vector and VRL.
Here’s to another great year! 🎄🎉

## Appendix

- [Vector release notes]({{< ref "/releases" >}})
- [VRL changelog](https://github.com/vectordotdev/vrl/blob/main/CHANGELOG.md)
- [Vector GitHub dashboard](https://vectordotdev.github.io/github-tools/vector/)
- [December 23 GitHub data collection for Vector](https://github.com/vectordotdev/github-tools/blob/976d3794bb0a8836e8e186013680c984881e2c1f/data/vectordotdev_vector/collection-metadata/issues.json) and [VRL](https://github.com/vectordotdev/github-tools/blob/976d3794bb0a8836e8e186013680c984881e2c1f/data/vectordotdev_vrl/collection-metadata/issues.json)
