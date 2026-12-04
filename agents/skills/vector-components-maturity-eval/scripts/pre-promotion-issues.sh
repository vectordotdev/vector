#!/usr/bin/env bash
# Runs the Phase 5 pre-promotion GitHub issue check for a single component:
#   1. All open issues with label "<kind>:<name>" (paginated, retried)
#   2. All open issues mentioning "<name>" (paginated, incomplete_results verified,
#      cursored past GitHub's 1000-result Search API cap, deduplicated, retried)
#   3. All comments for name-search hits with comments > 0 (paginated, retried)
#
# Usage: pre-promotion-issues.sh [--skip-comments] <kind> <name> [out_dir]
#   <kind>: source | transform | sink

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=agents/skills/vector-components-maturity-eval/scripts/lib.sh
source "${SCRIPT_DIR}/lib.sh"

require_cmd gh
require_cmd jq

SKIP_COMMENTS=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --skip-comments)
      SKIP_COMMENTS=1
      shift
      ;;
    -h|--help)
      echo "Usage: $0 [--skip-comments] <source|transform|sink> <name> [out_dir]"
      exit 0
      ;;
    -*)
      echo "ERROR: unknown option: $1" >&2
      exit 1
      ;;
    *)
      break
      ;;
  esac
done

if [ "$#" -lt 2 ] || [ "$#" -gt 3 ]; then
  echo "Usage: $0 [--skip-comments] <source|transform|sink> <name> [out_dir]" >&2
  exit 1
fi

KIND="$1"
NAME="$2"

case "$KIND" in
  source|transform|sink) ;;
  *)
    echo "ERROR: <kind> must be source, transform, or sink (got: ${KIND})" >&2
    exit 1
    ;;
esac

if ! [[ "$NAME" =~ ^[a-z0-9_]+$ ]]; then
  echo "ERROR: invalid component name: ${NAME}" >&2
  exit 1
fi

OUT_DIR="${3:-/tmp/vector-maturity-pre-promo/${KIND}_${NAME}}"
mkdir -p "$OUT_DIR"

LABELED_FILE="${OUT_DIR}/labeled.jsonl"
SEARCH_FILE="${OUT_DIR}/search.jsonl"
COMMENTS_FILE="${OUT_DIR}/comments.jsonl"

fetch_labeled_issues() {
  gh api --paginate -X GET repos/vectordotdev/vector/issues \
    -f state=open -f labels="${KIND}:${NAME}" -F per_page=100 \
    --jq '.[] | select(.pull_request == null) | {number, title, body, labels: [.labels[].name]}'
}

fetch_search_page() {
  local resp
  resp=$(gh api -X GET search/issues \
    -f q="$1" -f sort=created -f order=asc -F per_page=100 -F page="$2") || return 1
  if [ "$(printf '%s\n' "$resp" | jq -r '.incomplete_results')" != "false" ]; then
    echo "WARN: GitHub returned incomplete_results=true" >&2
    return 1
  fi
  printf '%s\n' "$resp"
}

# Paginates all open issues matching "<name>", cursoring past GitHub's 1000-result
# Search API cap via created:>=<last_created_at>.
search_open_issues() {
  local base_q="repo:vectordotdev/vector is:issue is:open \"$1\""
  local since="" page resp total n last_created q
  while :; do
    q="${base_q}${since:+ created:>=${since}}"
    last_created=""
    for page in $(seq 1 10); do
      resp=$(gh_retry fetch_search_page "$q" "$page") || return 1
      printf '%s\n' "$resp" | jq -c '.items[] | {number, title, body, comments, labels: [.labels[].name]}' || return 1
      total=$(printf '%s\n' "$resp" | jq -r '.total_count') || return 1
      n=$(printf '%s\n' "$resp" | jq -r '.items | length') || return 1
      last_created=$(printf '%s\n' "$resp" | jq -r '.items[-1].created_at // empty') || return 1
      if [ "$n" -lt 100 ] || [ $((page * 100)) -ge "$total" ]; then
        return 0
      fi
    done
    if [ -z "$last_created" ] || [ "$last_created" = "$since" ]; then
      echo "ERROR: search cursor stalled at ${since}" >&2
      return 1
    fi
    since="$last_created"
  done
}

fetch_issue_comments() {
  local num="$1"
  gh api --paginate -X GET "repos/vectordotdev/vector/issues/${num}/comments" \
    -F per_page=100 --jq '[.[].body]' \
    | jq -sc --argjson n "$num" '{number: $n, comments: (add // [])}'
}

tmp_labeled=$(mktemp "${LABELED_FILE}.XXXXXX")
tmp_search=$(mktemp "${SEARCH_FILE}.XXXXXX")
tmp_comments=$(mktemp "${COMMENTS_FILE}.XXXXXX")
trap 'rm -f "$tmp_labeled" "$tmp_search" "$tmp_comments"' EXIT

if ! gh_retry fetch_labeled_issues > "$tmp_labeled"; then
  echo "ERROR: labeled issue query failed after retries for ${KIND}:${NAME}" >&2
  exit 1
fi
mv "$tmp_labeled" "$LABELED_FILE"

if ! search_open_issues "$NAME" | jq -sc 'unique_by(.number)[]' > "$tmp_search"; then
  echo "ERROR: name search failed after retries for ${NAME}" >&2
  exit 1
fi
mv "$tmp_search" "$SEARCH_FILE"

labeled_count=$(wc -l < "$LABELED_FILE" | tr -d ' ')
search_count=$(wc -l < "$SEARCH_FILE" | tr -d ' ')

comments_fetched=0
comments_skipped=0
if [ "$SKIP_COMMENTS" -eq 0 ]; then
  : > "$tmp_comments"
  while IFS=$'\t' read -r num ccount; do
    [ -n "$num" ] || continue
    if [ "$ccount" -gt 0 ]; then
      if ! gh_retry fetch_issue_comments "$num" >> "$tmp_comments"; then
        echo "ERROR: comment fetch failed after retries for #${num}" >&2
        exit 1
      fi
      comments_fetched=$((comments_fetched + 1))
    else
      comments_skipped=$((comments_skipped + 1))
    fi
  done < <(jq -r '[.number, (.comments // 0)] | @tsv' "$SEARCH_FILE")
  mv "$tmp_comments" "$COMMENTS_FILE"
else
  rm -f -- "$tmp_comments" "$COMMENTS_FILE"
fi
trap - EXIT

echo "Pre-promotion issue check complete for ${KIND}:${NAME}"
echo "  labeled:  ${labeled_count} issues -> ${LABELED_FILE}"
echo "  search:   ${search_count} issues -> ${SEARCH_FILE}"
if [ "$SKIP_COMMENTS" -eq 0 ]; then
  echo "  comments: ${comments_fetched} issues fetched (${comments_skipped} skipped with 0 comments) -> ${COMMENTS_FILE}"
else
  echo "  comments: skipped (--skip-comments)"
fi
