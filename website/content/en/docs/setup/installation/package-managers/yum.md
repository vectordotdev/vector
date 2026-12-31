---
title: Install Vector using YUM
short: YUM
weight: 9
---

The [Yellowdog Updater, Modified][yum] (YUM) is a free and open-source command-line package-manager for Linux operating system using the RPM Package Manager.

The Vector YUM repository is available at [yum.vector.dev](https://yum.vector.dev).

If your existing repository configuration trusts only the previous Datadog
signing keys, [add the new key](/deprecations/#package-repository-signing-key)
before updating Vector.

## Installation

Add the repo:

```shell
curl -fsSL --proto '=https' --proto-redir '=https' \
  https://install.datadoghq.com/vector/setup.sh \
  -o vector-setup.sh &&
bash vector-setup.sh
```

Then you can install Vector:

```shell
sudo yum install vector
```

## Other actions

{{< tabs default="Upgrade Vector" >}}
{{< tab title="Upgrade Vector" >}}

```shell
sudo yum upgrade vector
```

{{< /tab >}}
{{< tab title="Uninstall Vector" >}}

```shell
sudo yum remove vector
```

{{< /tab >}}
{{< /tabs >}}

## Management

{{< jump "/docs/administration/management" "apt-dpkg-rpm-yum-pacman" >}}

[yum]: https://en.wikipedia.org/wiki/Yum_(software)
