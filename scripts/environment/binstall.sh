#!/usr/bin/env bash

set -eux
set -o pipefail

# shellcheck source=scripts/environment/download.sh
source "$(dirname "${BASH_SOURCE[0]}")/download.sh"
# shellcheck source=scripts/environment/extract-zip.sh
source "$(dirname "${BASH_SOURCE[0]}")/extract-zip.sh"

BINSTALL_VERSION="v1.14.1"
BINSTALL_SHA256SUM_X86_64_LINUX="e1d1231720e6ed497a4b0f8881b08f5df9ce1a938fb3ae6f2444e95eb601fe99"
BINSTALL_SHA256SUM_AARCH64_LINUX="17d69bcc07a0e38c912e7f596ed71b1f5f59dc8980da59890c5bc86c07e8506a"
BINSTALL_SHA256SUM_ARMV7_LINUX="e4ba720023e02b071aa805ae62412e94741c1bb0e0a2bb2b35896fec3d140128"
BINSTALL_SHA256SUM_AARCH64_DARWIN="07d46d31fb68ac10b906c5d39d611ded7787966f4ed15c598cb6175b45a2b069"
BINSTALL_SHA256SUM_X86_64_WINDOWS="a43fb6403e7286c08387c5d0f2780306da7a61c5f0a893761b160d3e2d1cee5a"

pushd "$(mktemp -d)"

base_url="https://github.com/cargo-bins/cargo-binstall/releases/download/${BINSTALL_VERSION}/cargo-binstall"

os="$(uname -s)"
machine="$(uname -m)"
sha256_check=(sha256sum --check)

if [ "$os" = "Darwin" ]; then
  sha256_check=(shasum -a 256 -c)
  if [ "$machine" = "arm64" ]; then
    url="${base_url}-aarch64-apple-darwin.zip"
    download_sha256sum="${BINSTALL_SHA256SUM_AARCH64_DARWIN}"
  else
    echo "Unsupported OS ${os} machine ${machine}"
    popd
    exit 1
  fi

  download_with_retry "$url" output.zip --retry 3 --proto '=https' --tlsv1.2
elif [ "$os" = "Linux" ]; then
  if [ "$machine" = "armv7l" ]; then
    target="armv7-unknown-linux-musleabihf"
    download_sha256sum="${BINSTALL_SHA256SUM_ARMV7_LINUX}"
  elif [ "$machine" = "aarch64" ]; then
    target="${machine}-unknown-linux-musl"
    download_sha256sum="${BINSTALL_SHA256SUM_AARCH64_LINUX}"
  elif [ "$machine" = "x86_64" ]; then
    target="${machine}-unknown-linux-musl"
    download_sha256sum="${BINSTALL_SHA256SUM_X86_64_LINUX}"
  else
    echo "Unsupported OS ${os} machine ${machine}"
    popd
    exit 1
  fi

  url="${base_url}-${target}.tgz"

  download_with_retry "$url" output.tgz --retry 3 --proto '=https' --tlsv1.2
elif [[ "$os" == MINGW64_NT-* ]]; then
  if [ "$machine" = "x86_64" ]; then
    target="${machine}-pc-windows-msvc"
    download_sha256sum="${BINSTALL_SHA256SUM_X86_64_WINDOWS}"
  else
    echo "Unsupported OS ${os} machine ${machine}"
    popd
    exit 1
  fi

  url="${base_url}-${target}.zip"
  download_with_retry "$url" output.zip --retry 3 --proto '=https' --tlsv1.2
else
    echo "Unsupported OS ${os}"
    popd
    exit 1
fi

printf '%s  %s\n' "${download_sha256sum}" "$(echo output.*)" | "${sha256_check[@]}"

case "$(echo output.*)" in
    *.zip) extract_zip output.zip . ;;
    *.tgz) tar -xvzf output.* ;;
    *) >&2 echo "output.* not found"; exit 1 ;;
esac

./cargo-binstall --self-install || ./cargo-binstall -y --force cargo-binstall
