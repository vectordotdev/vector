# shellcheck shell=bash
# Shared helpers for vector-components-maturity-eval scripts.

# Shared parent CUE files under website/cue/reference/components/sinks/ that
# define common configuration for component families rather than real components.
# shellcheck disable=SC2034
PARENT_SINKS=(
  aws_cloudwatch
  datadog
  gcp
  humio
  influxdb
  sematext
  splunk_hec
)

require_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "ERROR: required command not found: $1" >&2
    exit 1
  fi
}

is_parent_sink() {
  local name="$1" p
  for p in "${PARENT_SINKS[@]}"; do
    if [ "$name" = "$p" ]; then
      return 0
    fi
  done
  return 1
}

parent_sink_for() {
  local name="$1" p
  for p in "${PARENT_SINKS[@]}"; do
    if [[ "$name" == "${p}_"* ]]; then
      printf '%s\n' "$p"
      return 0
    fi
  done
  return 1
}

# Retry a command with backoff (default: 5 attempts, sleeps 5s/15s/30s/60s).
# Override delays for testing via GH_RETRY_DELAYS (space-separated, trailing 0).
# Buffers stdout to a temp file so failed paginated attempts never leak partial data.
gh_retry() {
  local tmp attempt=0 delay total
  local delays=()
  read -r -a delays <<< "${GH_RETRY_DELAYS:-5 15 30 60 0}"
  total="${#delays[@]}"

  tmp=$(mktemp) || return 1
  for delay in "${delays[@]}"; do
    attempt=$((attempt + 1))
    if "$@" > "$tmp"; then
      cat "$tmp"
      rm -f "$tmp"
      return 0
    fi
    if [ "$delay" -gt 0 ]; then
      echo "WARN: command failed (attempt ${attempt}/${total}), retrying in ${delay}s..." >&2
      sleep "$delay"
    fi
  done
  rm -f "$tmp"
  return 1
}
