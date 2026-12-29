---
what: "APT/YUM repository configuration that trusts only Datadog signing keys"
deprecated_since: "0.62.0"
removed_in: "0.64.0"
---

On **December 8, 2026**, Vector's APT and YUM repositories switched to a new
signing key. Add the new key to continue installing or updating packages.

On each host that you configured with `setup.vector.dev`, run the following
commands. The script adds the new key and keeps your
repository URL, channel, and existing trusted keys:

```sh
curl -fsSL --proto '=https' --proto-redir '=https' \
  https://install.datadoghq.com/vector/setup.sh \
  -o vector-setup.sh &&
bash vector-setup.sh --migrate
```

Refresh repository metadata and upgrade Vector:

```sh
# Debian / Ubuntu
sudo apt-get update && sudo apt-get install --only-upgrade vector
```

```sh
# RPM systems
sudo dnf --refresh upgrade vector
# If dnf is unavailable: sudo yum clean metadata && sudo yum update vector
```

For custom source layouts, add the [new public key][package-key] to the keyrings
referenced by APT's `Signed-By` or to YUM/DNF's `gpgkey` configuration, keeping
existing trusted keys.

[package-key]: https://install.datadoghq.com/vector/keys/vector-packages.asc
