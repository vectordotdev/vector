# When updating rust-toolchain.toml, refresh this tag and its index digest with
# docker buildx imagetools inspect docker.io/rust:<version>-slim-trixie
FROM docker.io/rust:1.100.1-slim-trixie@sha256:391b75c3f92c9be38199a8c5b93a4e05394f1b33e288aac99f327706f918a578

COPY scripts/environment/install-debian-build-deps.sh /
RUN bash /install-debian-build-deps.sh

# Provide `envsubst` (from gettext-base) so e2e compose services can render
# config templates with environment-variable substitution at container startup.
# Provide Net-SNMP's `snmptrap` (from snmp) for the snmp_trap integration tests.
RUN apt-get update && apt-get install -y --no-install-recommends gettext-base snmp && rm -rf /var/lib/apt/lists/*

COPY tests/data/ca/certs /certs

COPY scripts/environment/install-protoc.sh scripts/environment/download.sh /
COPY scripts/environment/prepare.sh /
COPY scripts/environment/binstall.sh /

WORKDIR /vector
COPY rust-toolchain.toml .

RUN bash /prepare.sh --modules=cargo-nextest,cargo-llvm-cov
RUN bash /install-protoc.sh
