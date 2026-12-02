#!/usr/bin/env bash
set -euo pipefail

sysroot=${VECTOR_GNU_SYSROOT:?}
gcc_target=${VECTOR_GNU_GCC_TARGET:?}
gcc_version=${VECTOR_GNU_GCC_VERSION:?}
target_lib="$sysroot/usr/lib64"
gcc_lib="$sysroot/usr/lib/gcc/$gcc_target/$gcc_version"

compiler=gcc
includes=()
if [[ "${0##*/}" == c++ ]]; then
  compiler=g++
  cxx_include="$sysroot/usr/include/c++/$gcc_version"
  includes=(-nostdinc++ -isystem "$cxx_include" -isystem "$cxx_include/$gcc_target" -isystem "$cxx_include/backward")
fi

exec "$compiler" --sysroot="$sysroot" -B"$target_lib/" -L"$target_lib" -L"$gcc_lib" \
  "-Wl,-rpath-link,$target_lib" "${includes[@]}" "$@"
