---
date: "2022-04-25"
title: "New `native` and `native_json` codecs"
description: ""
authors: ["lukesteensen"]
pr_numbers: []
release: "0.22.0"
hide_on_release_notes: false
badges:
  type: "announcement"
---

{{< info title="Vector 0.63.0 and later" >}}
`native_json` now writes Protobuf JSON (ProtoJSON) with a top-level `event` field.
The decoder still accepts the original format. See the
[current examples](#native-json-protojson). For rolling upgrades, see the
[0.63.0 release notes](/releases/0.63.0/).
{{< /info >}}

We have added new experimental `native` and `native_json` codecs that allow
users to provide Vector with data directly in its native format. This allows
simpler, more efficient configuration of some often-requested use cases.

## Native JSON in Vector 0.63.0 and later {#native-json-protojson}

Send these examples to a source configured with `decoding.codec: native_json`.

This example log contains the message `hello world` as base64 in `rawBytes` and
an RFC 3339 timestamp in a typed `timestamp` value.

```json
{
  "event": {
    "log": {
      "value": {
        "map": {
          "fields": {
            "message": { "rawBytes": "aGVsbG8gd29ybGQ=" },
            "timestamp": { "timestamp": "2019-10-12T07:20:50.520Z" }
          }
        }
      }
    }
  }
}
```

An incremental counter uses the same envelope.

```json
{
  "event": {
    "metric": {
      "name": "my_metric",
      "kind": "Incremental",
      "counter": { "value": 42 }
    }
  }
}
```

## Sending metrics to generic sources

Generic event sources like the `http` source or `exec` source can now directly
receive metrics rather than needing to pass them through a `log_to_metric`
transform.

For example, an `exec` source can now be configured to receive events via the
`native_json` codec:

```yaml
sources:
  in:
    type: "exec"
    mode: "scheduled"
    command: ["./scrape.sh"]
    decoding:
      codec: "native_json"
```

The following examples use the original JSON format. For example, `scrape.sh`
could emit counters with random values:

```bash
#!/usr/bin/env bash

echo $RANDOM | jq --raw-input --compact-output \
'{
  metric: {
    name: "my_metric",
    counter: {
      value: .|tonumber
    },
    kind: "incremental",
  }
}'
```

Vector would read in counters with random values.

In the original format, a log with a `message` and `timestamp` looks like this:

```json
{
  "log": {
    "message": "hello world",
    "timestamp": "2019-10-12T07:20:50.52Z"
  }
}
```

The [legacy CUE schema][cue schema] describes these examples. The original
format stores log timestamps as plain strings. The binary `native` codec uses
the same [Protobuf schema][proto schema] as the `vector` source and sink.

## Sending events between Vector instances

Another example use case is Vector-to-Vector communication via a transport other
than our existing gRPC-based `vector` source and sink. Using the `native`
encoding on a source/sink pair like `kafka` will utilize the same Protocol
Buffers-based encoding scheme, providing compact binary messages that
deserialize directly to the same native representation within Vector.

Example source configuration:

```yaml
sources:
  in:
    type: "kafka"
    bootstrap_servers: "localhost:9092"
    topics: ["vector"]
    decoding:
      codec: "native"
```

This would allow an instance of Vector to receive events from another Vector
instance that has a `kafka` sink configured like:

```yaml
sinks:
  out:
    type: "kafka"
    inputs: ["..."]
    bootstrap_servers: "localhost:9092"
    topic: "vector"
    encoding:
      codec: "native"
```

Note that the new `native` encoding option is not yet documented on sinks as we
are waiting until it is fully rolled out to document and announce the feature;
however, is available on `kafka` and some other sinks.

[cue schema]: https://github.com/vectordotdev/vector/blob/v0.22.0/lib/codecs/tests/data/native_encoding/schema.cue
[proto schema]: https://github.com/vectordotdev/vector/blob/master/lib/vector-core/proto/event.proto
