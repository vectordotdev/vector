#!/usr/bin/env bash
# Collects all open GitHub issues with issueType == "Bug" for vectordotdev/vector
# into a JSONL file and prints a concise summary (number + labels).
#
# Usage: collect-bugs.sh [output_jsonl]

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=agents/skills/vector-components-maturity-eval/scripts/lib.sh
source "${SCRIPT_DIR}/lib.sh"

require_cmd gh
require_cmd jq

OUT_FILE="${1:-/tmp/vector_bugs_raw.jsonl}"
mkdir -p "$(dirname "$OUT_FILE")"

fetch_open_bugs() {
  # shellcheck disable=SC2016 # $endCursor is a GraphQL variable, not a shell variable
  gh api graphql --paginate \
    --jq '.data.repository.issues.nodes[] | select(.issueType.name == "Bug")' \
    -f query='
query($endCursor: String) {
  repository(owner: "vectordotdev", name: "vector") {
    issues(first: 100, after: $endCursor, states: [OPEN]) {
      pageInfo { hasNextPage endCursor }
      nodes {
        number title url body createdAt
        issueType { name }
        labels(first: 100) { nodes { name } }
      }
    }
  }
}' | jq -c '.'
}

tmp_out=$(mktemp "${OUT_FILE}.XXXXXX")
trap 'rm -f "$tmp_out"' EXIT

if ! gh_retry fetch_open_bugs > "$tmp_out"; then
  echo "ERROR: gh api graphql failed after retries — check gh auth and network" >&2
  exit 1
fi

mv "$tmp_out" "$OUT_FILE"
trap - EXIT

jq -sr --arg out "$OUT_FILE" '
  "Fetched \(length) open Bug issues (saved to \($out)).",
  (.[] | "  #\(.number) labels=\([(.labels.nodes // [])[] | .name] | tojson)")
' "$OUT_FILE" || {
  echo "ERROR: failed to parse bug JSON in ${OUT_FILE}" >&2
  exit 1
}
