#!/usr/bin/env bash

# GET a URL into a file, retrying failures including GitHub's HTTP 618
# jwt:expired responses. Restart from the original URL to obtain a fresh
# redirect, and use --output so partial downloads are overwritten each time.
# A shell loop also works with curl < 7.71, without --retry-all-errors.
# Usage: download_with_retry <url> <output> [additional curl options...]
download_with_retry() {
  local url=$1
  local output=$2
  shift 2

  local attempt exit_code
  for attempt in 1 2 3 4 5 6; do
    if curl --fail --silent --show-error --location \
      --output "$output" "$@" "$url"; then
      return 0
    else
      exit_code=$?
    fi

    if [[ "$attempt" == 6 ]]; then
      return "$exit_code"
    fi
    echo "Download failed; retrying in 2 seconds (attempt $((attempt + 1))/6): $url" >&2
    sleep 2
  done
}
