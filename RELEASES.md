# Releases

This document covers Vector's releases and the relevant aspect for Vector users.

<!-- MarkdownTOC autolink="true" style="ordered" indent="   " -->

1. [Channels](#channels)
   1. [Stable channel](#stable-channel)
   2. [Nightly channel](#nightly-channel)
2. [Tracking](#tracking)
   1. [Stable channel](#stable-channel-1)
   2. [Nightly channel](#nightly-channel-1)
3. [Downloading](#downloading)
   1. [Verifying release downloads](#verifying-release-downloads)
4. [Cadence](#cadence)
   1. [Stable channel](#stable-channel-2)
   2. [Nightly channel](#nightly-channel-2)
5. [Support Policy](#support-policy)
6. [Guarantees](#guarantees)
7. [FAQ](#faq)
   1. [Which release type should I be using?](#which-release-type-should-i-be-using)

<!-- /MarkdownTOC -->

## Channels

### Stable channel

The stable release channel includes official Vector releases with a semantic
version.

### Nightly channel

The nightly channel is released nightly, based off of the current state of the
[`master` branch]. No guarantees are made with this branch. It may include
experimental or breaking changes.

## Tracking

### Stable channel

- Go to our [GitHub repository] and click the "watch" button in the top right.
  Click "Custom" and then "Releases" to only be notified for new releases.
  See the [GitHub subscription docs] for more info.
- Subscribe to the [Vector public calendar], release events are added.
- Follow [@vectordotdev] on Twitter.
- Head to our [chat], watch the `#announcements` channel, and configure
  notifications accordingly.
- If you are using a [package manager], you should be able to see the update
  available when updating your package lists.

### Nightly channel

Nightly releases are published every night.

## Downloading

Please head over to Vector's [download page].

### Verifying release downloads

Vector releases that include a `vector-<version>.intoto.jsonl` asset provide
signed build provenance for their uploaded packages, archives, and checksum
manifest. Download the file and bundle from the same [GitHub release] and
verify them with the [GitHub CLI]. Set `version` and `artifact` to the
release and file you want to verify.

```bash
version=X.Y.Z
artifact="vector-${version}-x86_64-unknown-linux-gnu.tar.gz"
bundle="vector-${version}.intoto.jsonl"

gh release download "v${version}" --repo vectordotdev/vector \
  --pattern "$artifact" --pattern "$bundle"
gh attestation verify "$artifact" --bundle "$bundle" \
  --repo vectordotdev/vector \
  --signer-workflow vectordotdev/vector/.github/workflows/publish.yml \
  --source-ref "refs/tags/v${version}"
```

## Cadence

### Stable channel

- **Every 6 weeks**
- Release patch fixes as needed to fix high-priority bugs and regressions from the last major or minor release
- Release daily builds representing the latest state of Vector for feedback

### Nightly channel

- **Every night**

## Support Policy

Vector currently supports only the latest minor release, as it remains in the 0.x version series. This support policy will be reviewed and may change with the release of version 1.0.0.

## Guarantees

Please see the [versioning policy].

## FAQ

### Which release type should I be using?

We always appreciate early feedback on Vector as we are developing it to help
ensure the highest quality releases.

If you are able to, running a nightly release of Vector allows you to
test out unreleased features and fixes and provide feedback to guide our
development. We aim to keep nightly as stable as possible through integration
testing, but there will occasionally be issues that slip through and are fixed
for the next nightly release. For example, you could choose to run the nightly
version in your development environments and save stable for production.
Otherwise, the stable release is your best bet.

[Vector public calendar]: https://calendar.vector.dev
[chat]: https://chat.vector.dev
[package manager]: https://vector.dev/docs/setup/installation/package-managers/
[download page]: https://vector.dev/download/
[GitHub release]: https://github.com/vectordotdev/vector/releases
[GitHub CLI]: https://cli.github.com/manual/gh_attestation_verify
[@vectordotdev]: https://twitter.com/vectordotdev
[GitHub repository]: https://github.com/vectordotdev/vector
[GitHub subscription docs]: https://docs.github.com/en/github/managing-subscriptions-and-notifications-on-github/managing-subscriptions-for-activity-on-github/viewing-your-subscriptions
[`master` branch]: https://github.com/vectordotdev/vector/tree/master
[versioning policy]: https://github.com/vectordotdev/vector/blob/master/VERSIONING.md
