# When updating rust-toolchain.toml, refresh this tag and its index digest with
# docker buildx imagetools inspect docker.io/rust:<version>-slim-trixie
FROM docker.io/rust:1.100.0-slim-trixie@sha256:24516ae4487ab804e3db145c93f7240e58e225587ab9b7c62ea31a218727bf67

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
