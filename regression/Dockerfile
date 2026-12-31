#
# VECTOR BUILDER
#
# Refresh the index digest with
# docker buildx imagetools inspect docker.io/rust:1-slim-trixie
FROM docker.io/rust:1-slim-trixie@sha256:391b75c3f92c9be38199a8c5b93a4e05394f1b33e288aac99f327706f918a578 AS builder

# Copy the whole scripts/environment/ tree so prepare.sh can source its sibling
# scripts on older checkouts in regression baseline builds.
COPY scripts/environment/ /scripts/environment/

RUN bash /scripts/environment/install-debian-build-deps.sh

WORKDIR /vector
COPY rust-toolchain.toml .

RUN bash /scripts/environment/prepare.sh --modules=rustup
RUN bash /scripts/environment/install-protoc.sh

COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/vector/target \
    /usr/bin/mold -run cargo build --bin vector --release && \
    cp target/release/vector .

#
# TARGET
#
FROM docker.io/debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
RUN apt-get update && apt-get dist-upgrade -y && apt-get -y --no-install-recommends install zlib1g ca-certificates libsasl2-2 && rm -rf /var/lib/apt/lists/*
COPY --from=builder /vector/vector /usr/bin/vector
RUN mkdir --parents --mode=0777 /var/lib/vector

# Smoke test
RUN ["/usr/bin/vector", "--version"]

ENTRYPOINT ["/usr/bin/vector"]
