#!/usr/bin/env bash

# This helper can be removed once the curl baseline upgrade tracked in
# https://github.com/vectordotdev/vector/issues/27389 is resolved.

# GET a release asset, retrying GitHub's HTTP 618 (jwt:expired) by requesting
# the original URL again. Let curl handle ordinary transient errors according
# to each caller's retry flags, including the server's Retry-After header.
# The 618 retry also works with the older curl in the cross-build images.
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
