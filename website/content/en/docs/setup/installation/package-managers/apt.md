---
title: Install Vector using APT
short: APT
weight: 1
---

[Advanced Package Tool][apt], or **APT**, is a free package manager that handles the installation and removal of software on [Debian], [Ubuntu], and other [Linux] distributions.

The Vector APT repository is available at [apt.vector.dev](https://apt.vector.dev).

## Supported architectures

* x86_64
* ARM64
* ARMv7

If your existing repository configuration trusts only the previous Datadog
signing keys, [add the new key](/deprecations/#package-repository-signing-key)
before updating Vector.

## Installation

First, add the Vector repo:

```shell
curl -fsSL --proto '=https' --proto-redir '=https' \
  https://install.datadoghq.com/vector/setup.sh \
  -o vector-setup.sh &&
bash vector-setup.sh
```

Then you can install the `vector` package:

```shell
sudo apt-get install vector
```

## Other actions

{{< tabs default="Upgrade Vector" >}}
{{< tab title="Upgrade Vector" >}}

```bash
sudo apt-get upgrade vector
```

{{< /tab >}}
{{< tab title="Uninstall Vector" >}}

```bash
sudo apt remove vector
```

{{< /tab >}}
{{< /tabs >}}

## Management

{{< jump "/docs/administration/management" "apt-dpkg-rpm-yum-pacman" >}}

[apt]: https://en.wikipedia.org/wiki/APT_(software)
[debian]: https://debian.org
[linux]: https://linux.org
[ubuntu]: https://ubuntu.com
