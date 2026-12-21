ARG TARGET=x86_64-unknown-linux-musl
ARG CROSS_SHA256

FROM docker.io/ubuntu:24.04@sha256:24737cef17f4e22b1977df7d9a05e77c4e28b7da5b8911f8d8ccda136bf3573c AS bootstrap

# Fetch the pinned host protoc with Ubuntu 24.04 curl and use its maintained
# CA store. The GNU toolchain stages keep their existing target sysroots.
# Refresh the signed metadata again if a mirror changes its indexes mid-update.
# hadolint ignore=DL3008
RUN set -eu; \
    for attempt in 1 2 3 4; do \
      if apt-get update --error-on=any; then break; fi; \
      if [ "$attempt" -eq 4 ]; then exit 1; fi; \
      rm -rf /var/lib/apt/lists/*; \
      sleep "$((attempt * 5))"; \
    done; \
    apt-get install -y --no-install-recommends ca-certificates curl unzip; \
    rm -rf /var/lib/apt/lists/*

COPY scripts/environment/install-protoc.sh scripts/environment/download.sh /
RUN bash /install-protoc.sh

FROM ghcr.io/cross-rs/${TARGET}@sha256:${CROSS_SHA256}

# Replace both the source certificates and generated links before any downloads.
RUN rm -rf /usr/share/ca-certificates /etc/ssl/certs && mkdir -p /etc/ssl/certs
COPY --from=bootstrap /usr/share/ca-certificates/ /usr/share/ca-certificates/
COPY --from=bootstrap /etc/ca-certificates.conf /etc/ca-certificates.conf
RUN update-ca-certificates --fresh

# Common steps for all targets
COPY scripts/cross/bootstrap-ubuntu.sh /
RUN /bootstrap-ubuntu.sh
COPY --from=bootstrap /usr/bin/protoc /usr/bin/protoc
RUN protoc --version

# Allow cmake to find pre-built dependencies (e.g. curl from curl-sys) that
# land in CMAKE_PREFIX_PATH rather than the cross sysroot.  The cross-rs
# toolchain.cmake sets CMAKE_FIND_ROOT_PATH_MODE_{LIBRARY,INCLUDE} to ONLY,
# which makes cmake ignore CMAKE_PREFIX_PATH entries outside the sysroot.
# Switching to BOTH lets FindCURL (and similar modules) locate libraries that
# Cargo crates like curl-sys build from source and expose via CMAKE_PREFIX_PATH.
RUN if [ -f /opt/toolchain.cmake ]; then \
      printf '\n# Allow finding pre-built cargo dependencies via CMAKE_PREFIX_PATH\nset(CMAKE_FIND_ROOT_PATH_MODE_LIBRARY BOTH)\nset(CMAKE_FIND_ROOT_PATH_MODE_INCLUDE BOTH)\n' >> /opt/toolchain.cmake; \
    fi

# Cargo links the target C++ archive from this directory for musl builds.
# Ask the compiler so this works across cross-rs toolchain layouts.
RUN if [ "$CROSS_CMAKE_CRT" = musl ]; then \
      libstdcxx=$("${CROSS_TOOLCHAIN_PREFIX}g++" -print-file-name=libstdc++.a) && \
      install -D -m 0644 "$libstdcxx" /lib/native-libs/libstdc++.a; \
    fi
