#!/usr/bin/env bash
# Export build facts to later GitHub Actions steps after version synchronization.
set -euo pipefail
if ! git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  sha=""; reason=not_a_git_checkout
elif ! status="$(git status --porcelain)"; then
  sha=""; reason=unknown
elif [ -n "$status" ]; then
  sha=""; reason=dirty_tree
elif ! sha="$(git rev-parse HEAD)"; then
  sha=""; reason=unknown
else
  reason=""
fi
printf 'AFT_BUILD_GIT_SHA=%s\nAFT_BUILD_GIT_SHA_ABSENCE_REASON=%s\n' "$sha" "$reason" >> "$GITHUB_ENV"
