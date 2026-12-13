#!/usr/bin/env bash

# GET a release asset, retrying GitHub's HTTP 618 (jwt:expired) by requesting
# the original URL again. Let curl handle ordinary transient errors according
# to each caller's retry flags, including the server's Retry-After header.
# AlmaLinux 8's curl lacks --retry-all-errors, so retry 618 here.
# Usage: download_with_retry <url> <output> [additional curl options...]
download_with_retry() {
  local url=$1
  local output=$2
  shift 2

  local attempt exit_code http_status
  for attempt in 1 2 3 4 5 6; do
    if http_status=$(curl --fail --silent --show-error --location \
      --write-out '%{http_code}' --output "$output" "$@" "$url"); then
      return 0
    else
      exit_code=$?
    fi

    if [[ "$exit_code" != 22 || "$http_status" != 618 || "$attempt" == 6 ]]; then
      return "$exit_code"
    fi
    echo "HTTP 618; retrying in 2 seconds (attempt $((attempt + 1))/6): $url" >&2
    sleep 2
  done
}

# Extract a ZIP archive into an existing directory.
extract_zip() {
  local archive=$1
  local destination=$2

  case "$(uname -s)" in
    MINGW*|MSYS*|CYGWIN*)
      # Use Windows' bsdtar explicitly. Git Bash can put GNU tar first on PATH.
      local windows_dir
      windows_dir="$(cygpath -u "${SystemRoot:-${SYSTEMROOT:-C:/Windows}}")" || return
      archive="$(cygpath -am "$archive")" || return
      destination="$(cygpath -am "$destination")" || return
      "${windows_dir}/System32/tar.exe" -xf "$archive" -C "$destination"
      ;;
    *) unzip -qq "$archive" -d "$destination" ;;
  esac
}
