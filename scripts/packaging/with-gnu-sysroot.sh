#!/usr/bin/env bash
set -euo pipefail

target=${1:?expected a native GNU target}
shift

case "$target" in
  x86_64-unknown-linux-gnu|aarch64-unknown-linux-gnu) ;;
  *) echo "Unsupported native packaging target $target" >&2; exit 1 ;;
esac
if [[ "$target" != "$(uname -m)-unknown-linux-gnu" || $# -eq 0 ]]; then
  echo "Expected a command and a GNU target matching the build host" >&2
  exit 1
fi

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
sysroot=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/vector-gnu-sysroot.XXXXXXXX")
trap 'rm -rf -- "$sysroot"' EXIT
container_tool=${CONTAINER_TOOL:-docker}

image=$("$container_tool" build --quiet --file "$script_dir/gnu-sysroot.Dockerfile" "$script_dir")
"$container_tool" run --rm --network none "$image" \
  tar --mode=u+rwX -C / -cf - usr/include usr/lib usr/lib64 usr/share/pkgconfig lib lib64 |
  tar -C "$sysroot" --no-same-owner -xf -

# Preserve the SDK layout when a library symlink has an absolute target.
# Convert such symlinks to relative paths inside the extracted sysroot.
while IFS= read -r -d '' link; do
  destination=$(readlink -- "$link")
  if [[ "$destination" == /* ]]; then
    relative=$(realpath -ms --relative-to="$(dirname -- "$link")" "$sysroot$destination")
    ln -sfn -- "$relative" "$link"
  fi
done < <(find "$sysroot/usr/lib" "$sysroot/usr/lib64" -type l -print0)

# Expand the GCC commands inside the SDK container.
# shellcheck disable=SC2016
gcc_info=$("$container_tool" run --rm --network none "$image" bash -ec 'printf "%s %s\n" "$(gcc -dumpmachine)" "$(gcc -dumpversion)"')
read -r gcc_target gcc_version <<< "$gcc_info"

export VECTOR_GNU_SYSROOT="$sysroot"
export VECTOR_GNU_GCC_TARGET="$gcc_target"
export VECTOR_GNU_GCC_VERSION="$gcc_version"
export PKG_CONFIG_SYSROOT_DIR="$sysroot"
export PKG_CONFIG_LIBDIR="$sysroot/usr/lib64/pkgconfig:$sysroot/usr/share/pkgconfig"
export PKG_CONFIG_PATH=
export BINDGEN_EXTRA_CLANG_ARGS="--sysroot=\"$sysroot\" ${BINDGEN_EXTRA_CLANG_ARGS:-}"

mkdir "$sysroot/bin"
ln -s "$script_dir/gnu-compiler.sh" "$sysroot/bin/cc"
ln -s "$script_dir/gnu-compiler.sh" "$sysroot/bin/c++"
export CC="$sysroot/bin/cc"
export CXX="$sysroot/bin/c++"

target_env=${target^^}
target_env=${target_env//-/_}
export "CARGO_TARGET_${target_env}_LINKER=$CC"
export "CARGO_TARGET_${target_env}_RUSTFLAGS=-C link-arg=-fuse-ld=bfd"

# CMake must find target headers and libraries in EL8 while finding build
# programs such as protoc on the Ubuntu host.
cat > "$sysroot/vector.cmake" <<EOF
set(CMAKE_SYSROOT "$sysroot")
set(CMAKE_LIBRARY_PATH "$sysroot/usr/lib64")
set(CMAKE_FIND_ROOT_PATH_MODE_PROGRAM NEVER)
set(CMAKE_FIND_ROOT_PATH_MODE_LIBRARY ONLY)
set(CMAKE_FIND_ROOT_PATH_MODE_INCLUDE ONLY)
set(CMAKE_FIND_ROOT_PATH_MODE_PACKAGE ONLY)
EOF
export CMAKE_TOOLCHAIN_FILE="$sysroot/vector.cmake"

"$@"
