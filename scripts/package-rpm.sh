#!/usr/bin/env bash
set -euo pipefail

# package-rpm.sh
#
# SUMMARY
#
#   Packages a .rpm file to be distributed in the YUM package manager.
#
# ENV VARS
#
#   $TARGET         a target triple. ex: arm64-apple-darwin (no default)

TARGET="${TARGET:?"You must specify a target triple, ex: arm64-apple-darwin"}"

#
# Local vars
#

PACKAGE_VERSION="${VECTOR_VERSION:-"$(${VDEV:-cargo vdev} version)"}"
ARCHIVE_NAME="vector-$PACKAGE_VERSION-$TARGET.tar.gz"
ARCHIVE_PATH="target/artifacts/$ARCHIVE_NAME"

#
# Header
#

echo "Packaging .rpm for $ARCHIVE_NAME"
echo "TARGET: $TARGET"

#
# Package
#

# RPM has a concept of releases, but we do not need this so every
# release is 1.
export RELEASE=1

# RPM uses `~` to order prereleases before the corresponding stable version.
CLEANED_VERSION="${PACKAGE_VERSION/-/\~}"
export CLEANED_VERSION="${CLEANED_VERSION//-/.}"

# The arch is the first part of the target
# For some architectures, like armv7hl it doesn't match the arch
# from Rust target triple and needs to be specified manually.
ARCH="${ARCH:-"$(echo "$TARGET" | cut -d'-' -f1)"}"

# Prepare rpmbuild dir
RPMBUILD_DIR="$(mktemp -td "rpmbuild.XXXX")"

# Create build dirs
for ITEM in RPMS SOURCES SPECS SRPMS BUILD; do
  rm -rf "${RPMBUILD_DIR:?}/${ITEM:?}"
  mkdir -p "$RPMBUILD_DIR/$ITEM"
done

# Init support data
mkdir -p \
  "$RPMBUILD_DIR/SOURCES/systemd"
cp -av distribution/systemd/. "$RPMBUILD_DIR/SOURCES/systemd"

# Copy the archive into the sources dir
cp -av "$ARCHIVE_PATH" "$RPMBUILD_DIR/SOURCES/vector-$ARCH.tar.gz"

# Determine the correct strip tool for cross-compilation.
case "$TARGET" in
  aarch64-*) STRIP_TOOL="aarch64-linux-gnu-strip" ;;
  armv7-*-gnueabihf) STRIP_TOOL="arm-linux-gnueabihf-strip" ;;
  *) STRIP_TOOL="strip" ;;
esac
# Fall back to the host's strip when building natively on the target arch
# (e.g., aarch64 native build doesn't have aarch64-linux-gnu-strip).
command -v "$STRIP_TOOL" >/dev/null 2>&1 || STRIP_TOOL="strip"

# `cargo vdev` runs this script with the environment from `.cargo/config.toml`,
# where SOURCE_DATE_EPOCH=0 makes the vendored OpenSSL build reproducible.
# rpmbuild would stamp that value as the package build time, so every package
# would claim to be built in 1970 and `dnf distro-sync` would reinstall it on
# each run. A SOURCE_DATE_EPOCH set to anything else is kept.
if [[ "${SOURCE_DATE_EPOCH:-}" == "0" ]]; then
  unset SOURCE_DATE_EPOCH
fi

# Perform the build.
rpmbuild \
  --define "_topdir $RPMBUILD_DIR" \
  --target "$ARCH-redhat-linux" \
  --define "_arch $ARCH" \
  --define "__strip $STRIP_TOOL" \
  --nodebuginfo \
  -ba distribution/rpm/vector.spec

#
# Move the RPM into the artifacts dir
#

ls "$RPMBUILD_DIR/RPMS/$ARCH"
mv -v "$RPMBUILD_DIR/RPMS/$ARCH/vector-$CLEANED_VERSION-$RELEASE.$ARCH.rpm" "target/artifacts/vector-${CLEANED_VERSION}-${RELEASE}.${ARCH}.rpm"
