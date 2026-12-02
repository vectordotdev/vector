FROM almalinux:8@sha256:2d0f2eb2a83cc09dbc2eb92fade4dbe8f709628149e81aa00aec70630406603b

# The release binaries run on EL8. Supply its headers, startup objects and
# native libraries to the compilers on the Ubuntu build host.
# hadolint ignore=DL3041
RUN dnf -y --setopt=install_weak_deps=False --setopt=timeout=30 install \
        gcc-c++ cyrus-sasl-devel glibc-devel openssl-devel tar zlib-devel \
    && mkdir -p /usr/share/pkgconfig \
    && dnf clean all
