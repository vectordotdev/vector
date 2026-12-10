#!/usr/bin/env bash
# Collects local git/CUE signals for all canonical Vector components (excluding
# shared parent sink files):
#   - Component inventory (kind/name)
#   - First commit date of the hand-written CUE file (age lower bound)
#   - 6-month commit count across hand-written, generated, and parent sink CUE files
#   - Any 6-month commits for that component that added changelog.d/*.breaking.md
#   - 6-month commit short SHAs and subjects
#
# Usage: collect-git-signals.sh [--since "6 months ago"]

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=agents/skills/vector-components-maturity-eval/scripts/lib.sh
source "${SCRIPT_DIR}/lib.sh"

require_cmd git

SINCE="6 months ago"
while [ "$#" -gt 0 ]; do
  case "$1" in
    --since)
      [ "$#" -ge 2 ] || { echo "ERROR: --since requires a value" >&2; exit 1; }
      SINCE="$2"
      shift 2
      ;;
    -h|--help)
      echo "Usage: $0 [--since \"6 months ago\"]"
      exit 0
      ;;
    *)
      echo "ERROR: unknown argument: $1" >&2
      exit 1
      ;;
  esac
done

REPO_ROOT="$(git rev-parse --show-toplevel)"
cd "$REPO_ROOT"

# Pre-index all commits in the churn window that added a breaking changelog fragment.
# Each line: "<full_sha> <short_sha>:<changelog_path>"
breaking_index=$(mktemp)
trap 'rm -f "$breaking_index"' EXIT

git log --since="$SINCE" --diff-filter=A --name-only --format="COMMIT %H %h" -- 'changelog.d/*.breaking.md' 2>/dev/null \
  | awk '
      /^COMMIT / { full=$2; short=$3; next }
      /^changelog\.d\/.*\.breaking\.md$/ { print full " " short ":" $0 }
    ' > "$breaking_index"

echo "# component|first_date|churn_count|breaking_fragments|commits"

for kind in sources transforms sinks; do
  for f in "website/cue/reference/components/${kind}"/*.cue; do
    [ -f "$f" ] || continue
    name="$(basename "$f" .cue)"
    if [ "$kind" = "sinks" ] && is_parent_sink "$name"; then
      continue
    fi

    first_date="$(git log --follow --format="%ad" --date=short -- "$f" 2>/dev/null | tail -1 || true)"

    generated="website/cue/reference/components/${kind}/generated/${name}.cue"
    paths=("$f")
    [ -f "$generated" ] && paths+=("$generated")

    if [ "$kind" = "sinks" ]; then
      if parent_name="$(parent_sink_for "$name")"; then
        parent="website/cue/reference/components/sinks/${parent_name}.cue"
        [ -f "$parent" ] && paths+=("$parent")
      fi
    fi

    shas="$(git log --since="$SINCE" --format="%H" -- "${paths[@]}" 2>/dev/null | sort -u || true)"
    if [ -n "$shas" ]; then
      count="$(printf '%s\n' "$shas" | wc -l | tr -d ' ')"
    else
      count=0
    fi

    breaking=""
    if [ "$count" -gt 0 ] && [ -s "$breaking_index" ]; then
      breaking="$(
        awk 'NR==FNR { seen[$1]=1; next } ($1 in seen) { print $2 }' \
          <(printf '%s\n' "$shas") "$breaking_index" \
        | paste -sd ',' -
      )"
    fi

    msgs="$(git log --since="$SINCE" --format="%h %s" -- "${paths[@]}" 2>/dev/null | sort -u || true)"
    safe_msgs="${msgs//|/\\|}"
    safe_msgs="${safe_msgs//$'\n'/;}"

    printf '%s/%s|%s|%s|%s|%s\n' "$kind" "$name" "$first_date" "$count" "$breaking" "$safe_msgs"
  done
done
