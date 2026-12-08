# APT and YUM package signing key change {#apt-yum-signing-key-change}

## Summary

Vector's APT and YUM repositories use a new signing key. Existing clients that
trust only the Datadog signing keys must add the new key to continue installing
and updating packages.

## Migration

Follow the [signing-key migration instructions](https://vector.dev/deprecations/#package-repository-signing-key)
on each affected host, then refresh the repository metadata and upgrade Vector.
Existing repository URLs and channels remain valid.

authors: pront
